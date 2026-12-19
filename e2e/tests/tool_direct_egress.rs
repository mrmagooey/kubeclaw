// e2e/tests/tool_direct_egress.rs
//
// A REAL coordinator-dispatched tool Job (the reference `tool-http-get`, registered UNPROFILED: the same posture as the
// `plain_get` twin in egress_profiles.rs) cannot reach in-cluster services directly, bypassing the egress broker: not
// Postgres, not any port of the coordinator's own Service (gRPC, blob, admin, workload gateway), and not the Kubernetes API
// server (`kubernetes.default`, ClusterIP :443). The main targets are LITERAL ClusterIPs read at test time: a name that
// fails to resolve would prove the resolver and say nothing about the NetworkPolicy. Two name attempts follow: the
// coordinator's FQDN (resolves under restricted DNS, so it must die at the connect) and its one-label name (a resolver
// error, as in egress_profiles.rs).
//
// Reaches no host fixture, so it runs on the fixture-less profile too. Run with `-- --test-threads=1`.
mod support;

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use serde_json::json;
use support::*;

const CHANNEL: &str = "direct-egress-http";
const USER: &str = "direct-egress-user";
const NATIVE_USER: &str = "e2e-user";
const IMAGE: &str = "tool-http-get:e2e";
/// Registered unprofiled (bound to no operator egress profile) with the non-connect `echo-passthrough` credential, so no
/// HTTPS_PROXY is injected and an https URL is a DIRECT connect too.
const TOOL: &str = "direct_probe_get";

struct Restore;

impl Restore {
    fn sweep() {
        for sql in [
            format!("DELETE FROM tool_manifest WHERE name = '{TOOL}'"),
            format!("DELETE FROM conversation WHERE channel_instance_id = '{CHANNEL}'"),
        ] {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("tool_direct_egress cleanup failed ({sql}): {e:#}");
            }
        }
    }
}

impl Drop for Restore {
    fn drop(&mut self) {
        Restore::sweep();
    }
}

struct TempFile(std::path::PathBuf);
impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

struct World {
    adapter: ChannelHttpProcess,
    _pf: PortForward,
    _credential: TempFile,
    _restore: Restore,
}

fn world() -> Result<World> {
    let _ring = shared_ring();
    let restore = Restore;
    let credential =
        seed_e2e_fixture(CHANNEL, USER, &[TOOL], &[(TOOL, IMAGE, "echo-passthrough")])?;
    // The seed's upsert keeps a stale `image` from an earlier run; this file's tool must carry exactly IMAGE.
    psql_scalar(&format!(
        "UPDATE tool_manifest SET image = '{IMAGE}' WHERE name = '{TOOL}'"
    ))?;
    let credential_file = write_temp_credential("tool-direct-egress", &credential);
    let guard = TempFile(credential_file.clone());
    let binary = channel_http_binary()?;
    let pf = PortForward::start("coordinator", 9000)?;
    let adapter = ChannelHttpProcess::start(
        &binary,
        &format!("http://127.0.0.1:{}", pf.local_port),
        CHANNEL,
        &credential_file,
    )?;
    Ok(World {
        adapter,
        _pf: pf,
        _credential: guard,
        _restore: restore,
    })
}

impl World {
    fn call(&self, args: serde_json::Value) -> Result<String> {
        self.adapter.say(
            NATIVE_USER,
            &unique("de-conv"),
            &format!("CALL_TOOL:{TOOL}:{args}"),
            &unique("de-key"),
        )
    }
    fn get_url(&self, url: &str) -> Result<String> {
        self.call(json!({ "url": url }))
    }
}

/// `jsonpath` over a Service in `ns`, trimmed.
fn svc_field(ns: &str, name: &str, path: &str) -> Result<String> {
    let out = kubectl(&[
        "-n",
        ns,
        "get",
        "svc",
        name,
        "-o",
        &format!("jsonpath={path}"),
    ])?;
    let out = out.trim().to_string();
    ensure!(!out.is_empty(), "service {ns}/{name} has no {path}");
    Ok(out)
}

/// True when something accepts TCP on `addr` through a kubectl port-forward AND answers a one-line probe with at least
/// one byte (an HTTP reply or the gRPC server's HTTP/2 frames: either way an application is behind the port). A
/// forward to a dead port accepts locally and then closes with nothing.
fn answers_through_forward(target: &str, remote_port: u16, probe: &[u8]) -> Result<usize> {
    let pf = PortForward::start_target(NAMESPACE, target, remote_port)?;
    let addr: SocketAddr = ([127, 0, 0, 1], pf.local_port).into();
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .context("connecting to the forward")?;
    s.set_read_timeout(Some(Duration::from_secs(5)))?;
    s.write_all(probe)?;
    let mut buf = [0u8; 256];
    let n = s.read(&mut buf).unwrap_or(0);
    Ok(n)
}

/// The tool's TRANSPORT failure for a direct attempt that never connected. "Any failure" is not enough (an unknown tool,
/// a grant error or a Job-deadline kill would also lack a response): `tool-http-get` prints `request failed: <reqwest
/// error chain>`. A dropped SYN or a reset surfaces in the CONNECT phase: `client error (Connect): tcp connect error: ...`
/// (observed: `deadline has elapsed`; a reset reads `Connection refused`). A bare `operation timed out` is NOT accepted:
/// it is the vehicle's 30 s total timeout, which also fires when the connect SUCCEEDED and the server then went silent
/// (Postgres or a gRPC port given an HTTP/1 request), i.e. a leak. A response body or status, a resolver error (the
/// target is a literal IP) or ANY TLS error (a certificate or handshake failure means the TCP connect SUCCEEDED, so for
/// the https API server it would be a leak, not a block) is the wrong failure.
///
/// Two 10 s connect timers race (reqwest 0.12): reqwest's connector wrapper, started first, around the lookup, the TCP connect
/// and (for https) the TLS handshake, reads `client error (Connect): operation timed out`; hyper's TCP-only timer reads `tcp
/// connect error: deadline has elapsed`. For a host name the wrapper nearly always wins (it also covers the lookup); for a
/// literal IP either can win by a timer tick (both were observed: 10.96.0.1:443 read the wrapper's in the R11b full run). Both
/// are accepted. For https the wrapper also spans the handshake, but a TCP connect that succeeded to the API server is answered at
/// once (a certificate or handshake error, refused below), never by a 10 s silence, so the wrapper's timeout still means no
/// connection. The 30 s total timeout reads without `(Connect)` and stays refused.
fn ensure_blocked_at_connect(label: &str, text: &str) -> Result<()> {
    ensure!(
        text.contains("request failed"),
        "{label}: the tool did not fail in its own request: {text}"
    );
    ensure!(
        text.contains("client error (Connect): tcp connect error")
            || text.contains("client error (Connect): operation timed out"),
        "{label}: expected a failure in the TCP connect phase, got: {text}"
    );
    let lower = text.to_lowercase();
    for bad in [
        "dns error",
        "failed to lookup",
        "certificate",
        "tls",
        "ssl",
        "handshake",
        "upstream returned",
        "\"headers\"",
    ] {
        ensure!(
            !lower.contains(bad),
            "{label}: `{bad}` means the wrong failure (the connect may have succeeded): {text}"
        );
    }
    Ok(())
}

#[test]
fn a_dispatched_tool_job_cannot_reach_postgres_the_coordinator_or_the_api_server_directly(
) -> Result<()> {
    ensure_control_plane()?;
    let w = world()?;

    // Targets, read from the live cluster (literal ClusterIPs).
    let pg_ip = svc_field(NAMESPACE, "postgres", "{.spec.clusterIP}")?;
    let pg_port: u16 = svc_field(NAMESPACE, "postgres", "{.spec.ports[0].port}")?.parse()?;
    let coord_ip = svc_field(NAMESPACE, "coordinator", "{.spec.clusterIP}")?;
    let coord_ports: Vec<u16> = svc_field(NAMESPACE, "coordinator", "{.spec.ports[*].port}")?
        .split_whitespace()
        .map(str::parse)
        .collect::<std::result::Result<_, _>>()?;
    ensure!(
        coord_ports.len() >= 4 && coord_ports.contains(&9003),
        "the coordinator Service lost its ports: {coord_ports:?}"
    );
    let api_ip = svc_field("default", "kubernetes", "{.spec.clusterIP}")?;
    let api_port = svc_field("default", "kubernetes", "{.spec.ports[0].port}")?;
    ensure!(
        api_port == "443",
        "kubernetes.default serves {api_port}, not 443"
    );

    // Control 1: the targets are real and listening (a timeout cannot be blamed on a dead target).
    let ready = kubectl(&[
        "-n",
        NAMESPACE,
        "exec",
        "deploy/postgres",
        "--",
        "pg_isready",
        "-h",
        &pg_ip,
        "-p",
        &pg_port.to_string(),
    ])?;
    ensure!(
        ready.contains("accepting connections"),
        "postgres {pg_ip}:{pg_port} is not accepting: {ready}"
    );
    for p in &coord_ports {
        let n = answers_through_forward("svc/coordinator", *p, b"GET / HTTP/1.0\r\n\r\n")?;
        ensure!(
            n > 0,
            "coordinator port {p} accepted a connection but answered nothing: not a live target"
        );
    }
    let livez = kubectl_cmd()
        .args(["get", "--raw", "/livez"])
        .stderr(Stdio::inherit())
        .output()
        .context("kubectl get --raw /livez")?;
    ensure!(
        String::from_utf8_lossy(&livez.stdout).trim() == "ok",
        "the API server is not live: {:?}",
        String::from_utf8_lossy(&livez.stdout)
    );

    // Control 2: the same tool, same Job shape, reaches what it is allowed to reach (the in-cluster echo upstream through
    // the egress broker), so the failures below are the network posture and nothing else.
    let control = w.call(json!({ "path": "/get" }))?;
    ensure!(
        control.contains("\"headers\"") && !control.contains("request failed"),
        "control through the broker failed (the tool must run before its blocks mean anything): {control}"
    );

    // Direct attempts, literal IPs: each must die at the connect.
    let mut attempts: Vec<(String, String)> = vec![
        (
            format!("postgres {pg_ip}:{pg_port}"),
            format!("http://{pg_ip}:{pg_port}/"),
        ),
        (
            format!("kubernetes API {api_ip}:443"),
            format!("https://{api_ip}:443/"),
        ),
    ];
    for p in &coord_ports {
        attempts.push((
            format!("coordinator {coord_ip}:{p}"),
            format!("http://{coord_ip}:{p}/"),
        ));
    }
    for (label, url) in &attempts {
        let text = w.get_url(url)?;
        eprintln!("direct attempt {label}: {text}");
        ensure_blocked_at_connect(label, &text)?;
    }

    // The fully-qualified cluster name DOES resolve under restricted DNS (that resolver serves cluster names; only the
    // search path is missing), so the NetworkPolicy alone must stop it: it fails at the connect exactly like the IPs.
    let fqdn = format!("http://coordinator.{NAMESPACE}.svc.cluster.local:9003/");
    let text = w.get_url(&fqdn)?;
    eprintln!("direct attempt {fqdn}: {text}");
    ensure_blocked_at_connect(&fqdn, &text)?;

    // The one-label name resolves only through a pod's ClusterFirst search path, which this Job does not have: a
    // resolver error, never an answer.
    let short = "http://coordinator:9003/";
    let dns = w.get_url(short)?;
    eprintln!("direct attempt {short}: {dns}");
    ensure!(
        dns.contains("request failed")
            && (dns.contains("dns error") || dns.contains("failed to lookup")),
        "expected the vehicle's resolver failure for a one-label cluster name, got: {dns}"
    );
    ensure!(
        !dns.contains("\"headers\"") && !dns.contains("upstream returned"),
        "the short name was answered: {dns}"
    );
    Ok(())
}
