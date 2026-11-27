//! Managed volumes end to end (docs/specs/2026-11-26-v2-managed-volumes.md section 5). Vehicle: `tool-sandbox-fixture:e2e`, an alpine image
//! whose busybox supplies `/bin/touch`, `/bin/ls` and `/bin/cat`. Tools are registered like e2e/tests/exec_templates.rs (the seed command
//! registers the rows, a direct UPDATE of `tool_manifest` adds the `exec` template and the `volumes` declaration: the admin route needs a
//! digest-pinned image, the fixture is the locally built `:e2e` tag). Volume CLASSES are registered through the admin API (`kubeclaw-admin
//! volume put`), which also proves the coordinator's PVC rights from the optional component deploy/components/managed-volumes and the
//! overlay's `KUBECLAW_VOLUMES=true`. The cluster's default StorageClass is minikube's `standard` (hostpath, Immediate binding, reclaim
//! Delete), so principal classes need no `storage_class`.
//!
//! Classes: `e2e-vol-user` (principal, 64 MiB, mounted by the command tools at `/data`), `e2e-vol-work` (principal, mounted at `/work` of
//! the per-call sandbox `box-vol`) and, in the read-only test only, `e2e-vol-ro` (deployment, over the operator PVC `e2e-vol-ro-claim`
//! created here with `ReadWriteMany`, mounted by `vol_ro_touch` and `vol_ro_cat` at `/ro`). Three users on three channels: `vol-a` and
//! `vol-b` hold every grant, `vol-c` holds the tool grants but no `invoke volume:<class>`. A Drop guard deletes the rows, classes,
//! grants, PVCs, conversations and users (a forced pod delete first, since a PVC cannot go while a pod uses it). Tests share one lock.
mod support;

use std::sync::Mutex;
use std::time::Duration;

use anyhow::{anyhow, ensure, Context, Result};
use serde_json::{json, Value};
use support::*;

static SERIAL: Mutex<()> = Mutex::new(());

const NATIVE_USER: &str = "e2e-user";
const IMAGE: &str = "tool-sandbox-fixture:e2e";
const USERS: [(&str, &str); 3] = [("vol-a", "vol-http-a"), ("vol-b", "vol-http-b"), ("vol-c", "vol-http-c")];
const CLASS_USER: &str = "e2e-vol-user";
const CLASS_WORK: &str = "e2e-vol-work";
const CLASS_RO: &str = "e2e-vol-ro";
const RO_CLAIM: &str = "e2e-vol-ro-claim";
const SEED_POD: &str = "e2e-vol-ro-seed";
const SANDBOX: &str = "box-vol";
const SANDBOX_TOOL: &str = "kubeclaw/sandbox_exec";
const ADMIN_USER: &str = "vol-admin";
const ADMIN_PASSWORD: &str = "correct-horse-battery-vol-e2e";
const TOOLS: [&str; 3] = ["vol_touch", "vol_ls", "vol_cat"];
const RO_TOOLS: [&str; 2] = ["vol_ro_touch", "vol_ro_cat"];
/// The erase marks the rows at once; the sweep runs every 60 s, deletes the PVC (the hostpath provisioner reclaims quickly) and drops the row.
const ERASE_BUDGET: Duration = Duration::from_secs(150);

struct Restore;

impl Restore {
    fn sweep(&self) {
        // Pods first (a PVC in use only terminates once its pods are gone), then rows, manifests, grants, classes, PVCs, users.
        for args in [
            vec!["-n", NAMESPACE, "delete", "pod", SEED_POD, "--grace-period=0", "--force", "--wait=false", "--ignore-not-found"],
            vec!["-n", NAMESPACE, "delete", "pods", "-l", "kubeclaw.io/tool in (vol_touch,vol_ls,vol_cat,vol_ro_touch,vol_ro_cat)", "--grace-period=0", "--force", "--wait=false", "--ignore-not-found"],
        ] {
            let _ = kubectl(&args);
        }
        let tools = TOOLS.iter().chain(RO_TOOLS.iter()).map(|t| format!("'{t}'")).collect::<Vec<_>>().join(", ");
        let classes = format!("'{CLASS_USER}', '{CLASS_WORK}', '{CLASS_RO}'");
        let users = USERS.iter().map(|(u, _)| format!("'{u}'")).collect::<Vec<_>>().join(", ");
        let channels = USERS.iter().map(|(_, c)| format!("'{c}'")).collect::<Vec<_>>().join(", ");
        for sql in [
            format!("DELETE FROM managed_volume WHERE class IN ({classes})"),
            format!("DELETE FROM tool_manifest WHERE name IN ({tools})"),
            format!("DELETE FROM sandbox_manifest WHERE name = '{SANDBOX}'"),
            format!("DELETE FROM volume_class WHERE name IN ({classes})"),
            "DELETE FROM role WHERE name LIKE 'e2e-fixture-volume:e2e-vol-%' OR name LIKE 'e2e-fixture-sandbox:box-vol-%'".to_string(),
            format!("DELETE FROM conversation WHERE channel_instance_id IN ({channels})"),
            format!("DELETE FROM \"user\" WHERE username IN ({users})"),
        ] {
            if let Err(e) = psql_scalar(&sql) {
                eprintln!("managed_volumes cleanup failed ({sql}): {e:#}");
            }
        }
        // Every PVC the coordinator labelled (whatever its class), then the operator's own claim.
        let _ = kubectl(&["-n", NAMESPACE, "delete", "pvc", "-l", "kubeclaw.io/volume=true", "--wait=false", "--ignore-not-found"]);
        let _ = kubectl(&["-n", NAMESPACE, "delete", "pvc", RO_CLAIM, "--wait=false", "--ignore-not-found"]);
    }
}

impl Drop for Restore {
    fn drop(&mut self) {
        self.sweep();
    }
}

struct Actor {
    username: &'static str,
    adapter: ChannelHttpProcess,
}

struct Env {
    actors: Vec<Actor>,
    admin: AdminSession,
    _coord_pf: PortForward,
    _restore: Restore,
    _serial: std::sync::MutexGuard<'static, ()>,
}

fn tool_schema(properties: Value, required: &[&str]) -> Value {
    json!({"type": "object", "properties": properties, "required": required, "additionalProperties": false})
}

fn set_tool(name: &str, schema: Value, argv: Value, class: &str, path: &str) -> Result<()> {
    let exec = json!({"argv": argv});
    let volumes = json!([{"class": class, "path": path}]);
    let tag = psql_scalar(&format!(
        "UPDATE tool_manifest SET args_json_schema = '{schema}'::jsonb, exec = '{exec}'::jsonb, volumes = '{volumes}'::jsonb, \
         timeout_seconds = 60, needs_workspace = false WHERE name = '{name}'"
    ))?;
    ensure!(tag == "UPDATE 1", "registering {name}: unexpected psql tag {tag:?}");
    Ok(())
}

fn path_schema() -> Value {
    tool_schema(json!({"path": {"type": "string"}}), &["path"])
}

fn put_class(admin: &AdminSession, body: &Value) -> Result<()> {
    let file = std::env::temp_dir().join(format!("{}.json", unique("vol-class")));
    std::fs::write(&file, body.to_string())?;
    let (ok, out, err) = run_admin_cli(&admin.binary, &admin.addr, &["volume", "put", "--file", file.to_str().unwrap(), "--token", &admin.token], None)?;
    let _ = std::fs::remove_file(&file);
    ensure!(ok, "volume put {body}: {err} {out}");
    Ok(())
}

impl Env {
    fn start(with_ro: bool) -> Result<Self> {
        ensure_control_plane()?;
        let serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
        let _ring = shared_ring();
        let restore = Restore;
        restore.sweep();
        // An earlier run's PVCs may still be terminating: wait until none of ours is listed.
        wait_until(
            "earlier test PVCs to disappear",
            Duration::from_secs(90),
            Duration::from_secs(2),
            || Ok(if live_pvcs("kubeclaw.io/volume=true")?.is_empty() { Some(()) } else { None }),
            || format!("{:?}", live_pvcs("kubeclaw.io/volume=true")),
        )?;
        let admin = admin_session(ADMIN_USER, ADMIN_PASSWORD)?;
        let channel_pf = PortForward::start("coordinator", 9000)?;
        let binary = channel_http_binary()?;

        if with_ro {
            create_operator_claim()?;
            put_class(&admin, &json!({"name": CLASS_RO, "scope": "deployment", "claim": RO_CLAIM, "description": "e2e operator data"}))?;
        }
        put_class(&admin, &json!({"name": CLASS_USER, "scope": "principal", "size_mib": 64, "idle_days": 1, "description": "e2e user storage"}))?;
        put_class(&admin, &json!({"name": CLASS_WORK, "scope": "principal", "size_mib": 64, "idle_days": 1, "description": "e2e sandbox work"}))?;

        let mut actors = Vec::new();
        for (i, (user, channel)) in USERS.iter().enumerate() {
            let mut extra: Vec<String> = Vec::new();
            let mut tools: Vec<&str> = TOOLS.to_vec();
            if with_ro {
                tools.extend(RO_TOOLS);
            }
            for t in &tools {
                extra.extend(["--register-tool".to_string(), format!("{t}:{IMAGE}:"), "--grant-tool".to_string(), (*t).to_string()]);
            }
            // vol-c gets the tool grants only: the volume grants below are what the missing-grant test lacks.
            let mut grants: Vec<String> = Vec::new();
            if i < 2 {
                grants.extend([format!("volume:{CLASS_USER}"), format!("volume:{CLASS_WORK}"), format!("sandbox:{SANDBOX}")]);
                if with_ro {
                    grants.push(format!("volume:{CLASS_RO}"));
                }
            }
            let grant_refs: Vec<&str> = grants.iter().map(String::as_str).collect();
            let extra_refs: Vec<&str> = extra.iter().map(String::as_str).collect();
            let credential = seed_e2e_fixture_with_capability_and(channel, user, &grant_refs, &[], &extra_refs)?;
            let file = write_temp_credential(&format!("managed-volumes-{channel}"), &credential);
            let adapter = ChannelHttpProcess::start(&binary, &format!("http://127.0.0.1:{}", channel_pf.local_port), channel, &file)?;
            actors.push(Actor { username: user, adapter });
        }

        set_tool("vol_touch", path_schema(), json!(["/bin/touch", "{path}"]), CLASS_USER, "/data")?;
        set_tool("vol_ls", path_schema(), json!(["/bin/ls", "{path}"]), CLASS_USER, "/data")?;
        set_tool("vol_cat", path_schema(), json!(["/bin/cat", "{path}"]), CLASS_USER, "/data")?;
        if with_ro {
            set_tool("vol_ro_touch", path_schema(), json!(["/bin/touch", "{path}"]), CLASS_RO, "/ro")?;
            set_tool("vol_ro_cat", path_schema(), json!(["/bin/cat", "{path}"]), CLASS_RO, "/ro")?;
        }
        let limits = json!({"timeout_seconds": 30, "cpu": "1", "memory": "512Mi", "output_max_bytes": 262144, "work_mib": 256});
        let commands = json!({"mode": "allowlist", "allow": ["/bin/touch", "/bin/ls"]});
        let volumes = json!([{"class": CLASS_WORK, "path": "/work"}]);
        let tag = psql_scalar(&format!(
            "INSERT INTO sandbox_manifest (name, image, description, commands, network, credentials, limits, approval, volumes) \
             VALUES ('{SANDBOX}', '{IMAGE}', 'e2e fixture volume sandbox', '{commands}'::jsonb, 'none', '{{}}', '{limits}'::jsonb, 'never', '{volumes}'::jsonb)"
        ))?;
        ensure!(tag == "INSERT 0 1", "seeding sandbox {SANDBOX}: unexpected psql tag {tag:?}");
        Ok(Env { actors, admin, _coord_pf: channel_pf, _restore: restore, _serial: serial })
    }

    fn actor(&self, username: &str) -> &Actor {
        self.actors.iter().find(|a| a.username == username).expect("known actor")
    }

    fn tool(&self, username: &str, conv: &str, tool: &str, args: &Value) -> Result<String> {
        self.actor(username).adapter.say(NATIVE_USER, conv, &format!("CALL_TOOL:{tool}:{args}"), &unique("vol-key"))
    }

    fn admin_cli(&self, args: &[&str]) -> Result<(bool, String, String)> {
        let mut full: Vec<&str> = args.to_vec();
        full.extend(["--token", &self.admin.token]);
        run_admin_cli(&self.admin.binary, &self.admin.addr, &full, None)
    }
}

/// The tool output lines of a reply: fake-llm answers a tool result with "tool result received: <content>", so the first line carries that
/// prefix in front of the command's first output line.
fn output_lines(text: &str) -> impl Iterator<Item = &str> {
    text.lines().map(|l| l.strip_prefix("tool result received: ").unwrap_or(l).trim())
}

/// (name, phase) of the PVCs matching `selector` that are not terminating (filtered in Rust: a PVC from an earlier test may still be listed
/// with a deletionTimestamp).
fn live_pvcs(selector: &str) -> Result<Vec<(String, String)>> {
    let out = kubectl(&["-n", NAMESPACE, "get", "pvc", "-l", selector, "-o", "json"])?;
    let v: Value = serde_json::from_str(&out).with_context(|| format!("kubectl get pvc: {out}"))?;
    Ok(v["items"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter(|i| i["metadata"]["deletionTimestamp"].is_null())
        .map(|i| (i["metadata"]["name"].as_str().unwrap_or_default().to_string(), i["status"]["phase"].as_str().unwrap_or_default().to_string()))
        .collect())
}

/// The PVC names recorded for a user's rows of `class`.
fn row_pvcs(username: &str, class: &str) -> Result<Vec<String>> {
    let out = psql_scalar(&format!(
        "SELECT coalesce(string_agg(m.pvc_name, E'\\n'), '') FROM managed_volume m JOIN \"user\" u ON u.id = m.principal \
         WHERE u.username = '{username}' AND m.class = '{class}' AND m.state <> 'erasing'"
    ))?;
    Ok(out.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect())
}

fn create_operator_claim() -> Result<()> {
    kubectl_apply(&format!(
        "apiVersion: v1\nkind: PersistentVolumeClaim\nmetadata:\n  name: {RO_CLAIM}\nspec:\n  accessModes: [ReadWriteMany]\n  resources:\n    requests:\n      storage: 64Mi\n"
    ))?;
    // Seed one file through a one-off pod (the coordinator never writes a deployment claim).
    let pod = json!({
        "apiVersion": "v1", "kind": "Pod",
        "metadata": {"name": SEED_POD, "namespace": NAMESPACE},
        "spec": {
            "restartPolicy": "Never",
            "securityContext": {"runAsNonRoot": true, "runAsUser": 65532, "runAsGroup": 65532, "fsGroup": 65532, "seccompProfile": {"type": "RuntimeDefault"}},
            "containers": [{
                "name": "seed", "image": IMAGE, "imagePullPolicy": "IfNotPresent",
                "command": ["/bin/sh", "-c", "echo seeded-by-operator > /ro/seed.txt"],
                "securityContext": {"allowPrivilegeEscalation": false, "capabilities": {"drop": ["ALL"]}},
                "volumeMounts": [{"name": "d", "mountPath": "/ro"}]
            }],
            "volumes": [{"name": "d", "persistentVolumeClaim": {"claimName": RO_CLAIM}}]
        }
    });
    kubectl_apply(&pod.to_string())?;
    wait_until(
        "the seed pod to finish",
        Duration::from_secs(120),
        Duration::from_secs(2),
        || {
            let phase = kubectl(&["-n", NAMESPACE, "get", "pod", SEED_POD, "-o", "jsonpath={.status.phase}"])?;
            ensure!(phase.trim() != "Failed", "the seed pod failed");
            Ok(if phase.trim() == "Succeeded" { Some(()) } else { None })
        },
        || kubectl(&["-n", NAMESPACE, "describe", "pod", SEED_POD]).unwrap_or_default(),
    )?;
    let _ = kubectl(&["-n", NAMESPACE, "delete", "pod", SEED_POD, "--grace-period=0", "--force", "--wait=false", "--ignore-not-found"]);
    Ok(())
}

#[test]
fn files_persist_across_conversations_stay_private_and_erasure_deletes_the_pvc() -> Result<()> {
    let env = Env::start(false)?;
    let (conv1, conv2) = (unique("vol-conv"), unique("vol-conv"));

    // (a) User A writes in conversation 1 and reads in conversation 2.
    let w = env.tool("vol-a", &conv1, "vol_touch", &json!({"path": "/data/kept.txt"}))?;
    ensure!(!w.contains("exit ") && !w.contains("unknown tool") && !w.contains("not enabled"), "touch failed (is the managed-volumes component installed and KUBECLAW_VOLUMES set?): {w:?}");
    let r = env.tool("vol-a", &conv2, "vol_ls", &json!({"path": "/data"}))?;
    ensure!(output_lines(&r).any(|l| l == "kept.txt"), "a second conversation of the same user should see the file: {r:?}");

    // Exactly one PVC for A's row, labelled and Bound.
    let rows = row_pvcs("vol-a", CLASS_USER)?;
    ensure!(rows.len() == 1, "expected one live row for vol-a: {rows:?}");
    let pvcs = live_pvcs(&format!("kubeclaw.io/volume=true,kubeclaw.io/volume-class={CLASS_USER}"))?;
    ensure!(pvcs.len() == 1 && pvcs[0].0 == rows[0], "expected exactly the PVC of vol-a's row, got {pvcs:?} for {rows:?}");
    wait_until(
        "the PVC to be Bound",
        Duration::from_secs(60),
        Duration::from_secs(2),
        || Ok(if live_pvcs(&format!("kubeclaw.io/volume-class={CLASS_USER}"))?.iter().any(|(_, p)| p == "Bound") { Some(()) } else { None }),
        || format!("{:?}", live_pvcs(&format!("kubeclaw.io/volume-class={CLASS_USER}"))),
    )?;

    // (b) User B does not see A's file and gets a PVC of their own.
    let b = env.tool("vol-b", &unique("vol-conv"), "vol_ls", &json!({"path": "/data"}))?;
    ensure!(!output_lines(&b).any(|l| l == "kept.txt"), "user B must not see user A's file: {b:?}");
    let b_rows = row_pvcs("vol-b", CLASS_USER)?;
    ensure!(b_rows.len() == 1 && b_rows[0] != rows[0], "B should hold a different PVC: {b_rows:?} vs {rows:?}");
    ensure!(live_pvcs(&format!("kubeclaw.io/volume=true,kubeclaw.io/volume-class={CLASS_USER}"))?.len() == 2, "two users, two PVCs");

    // A per-call sandbox with a `/work` volume keeps its files across calls and conversations too.
    let sb = |conv: &str, argv: &[&str]| env.tool("vol-a", conv, SANDBOX_TOOL, &json!({"sandbox": SANDBOX, "argv": argv}));
    let t = sb(&conv1, &["touch", "/work/sbx.txt"])?;
    ensure!(!t.contains("exit ") && !t.contains("not enabled") && !t.contains("unknown tool"), "sandbox touch failed: {t:?}");
    let l = sb(&conv2, &["ls", "/work"])?;
    ensure!(output_lines(&l).any(|l| l == "sbx.txt"), "the /work volume should persist across conversations: {l:?}");
    let work_rows = row_pvcs("vol-a", CLASS_WORK)?;
    ensure!(work_rows.len() == 1, "expected one /work volume row: {work_rows:?}");

    // (d) Erasing user A reports pending volumes, and their PVCs are gone within the sweep interval; B's survives.
    let a_pvcs = [rows[0].clone(), work_rows[0].clone()];
    let (ok, _, err) = env.admin_cli(&["user", "disable", "vol-a"])?;
    ensure!(ok, "disable: {err}");
    let (ok, out, err) = env.admin_cli(&["user", "erase", "vol-a"])?;
    ensure!(ok, "erase: {err}");
    let report = first_json_object(&out)?;
    let pending = report["volumes_pending"].as_u64().ok_or_else(|| anyhow!("no volumes_pending in {out}"))?;
    ensure!(pending >= 2, "both of A's volumes should be pending: {out}");
    wait_until(
        "A's PVCs to be deleted",
        ERASE_BUDGET,
        Duration::from_secs(3),
        || Ok(if live_pvcs("kubeclaw.io/volume=true")?.iter().all(|(n, _)| !a_pvcs.contains(n)) { Some(()) } else { None }),
        || format!("{:?}; rows: {:?}", live_pvcs("kubeclaw.io/volume=true"), psql_scalar("SELECT string_agg(pvc_name || ' ' || state, ', ') FROM managed_volume")),
    )?;
    ensure!(live_pvcs("kubeclaw.io/volume=true")?.iter().any(|(n, _)| *n == b_rows[0]), "B's PVC must survive A's erasure");
    Ok(())
}

#[test]
fn a_deployment_class_is_read_only_and_the_operator_pvc_survives() -> Result<()> {
    let env = Env::start(true)?;
    let conv = unique("vol-conv");
    // (e) The operator's file is readable.
    let r = env.tool("vol-a", &conv, "vol_ro_cat", &json!({"path": "/ro/seed.txt"}))?;
    ensure!(output_lines(&r).any(|l| l == "seeded-by-operator"), "the seeded file should be readable: {r:?}");
    // A write fails: the claim is mounted read-only.
    let w = env.tool("vol-a", &conv, "vol_ro_touch", &json!({"path": "/ro/new.txt"}))?;
    ensure!(w.contains("exit ") && w.contains("Read-only file system"), "writing a deployment volume must fail read-only: {w:?}");
    // The coordinator created no PVC for the deployment class.
    ensure!(live_pvcs("kubeclaw.io/volume=true")?.is_empty(), "a deployment class has no managed PVC: {:?}", live_pvcs("kubeclaw.io/volume=true"));

    // The class cannot be deleted while a tool names it; once the tools are gone the delete succeeds and the operator PVC stays.
    let (ok, _, err) = env.admin_cli(&["volume", "delete", CLASS_RO])?;
    ensure!(!ok && err.contains("conflict"), "a class named by a tool must not be deleted: {err}");
    ensure!(psql_scalar(&format!("SELECT count(*) FROM volume_class WHERE name = '{CLASS_RO}'"))? == "1", "the refused delete must leave the class in place");
    psql_scalar(&format!("DELETE FROM tool_manifest WHERE name IN ('{}', '{}')", RO_TOOLS[0], RO_TOOLS[1]))?;
    let (ok, _, err) = env.admin_cli(&["volume", "delete", CLASS_RO])?;
    ensure!(ok, "volume delete: {err}");
    ensure!(psql_scalar(&format!("SELECT count(*) FROM volume_class WHERE name = '{CLASS_RO}'"))? == "0", "the class should be gone");
    // Give the sweep one tick (it runs every 60 s): the operator claim is unlabelled (no `kubeclaw.io/volume`), so the sweep never lists it,
    // and it is not a managed `kc-vol-*` name, so nothing could delete it.
    std::thread::sleep(Duration::from_secs(65));
    let claim = kubectl(&["-n", NAMESPACE, "get", "pvc", RO_CLAIM, "-o", "jsonpath={.metadata.name} {.metadata.deletionTimestamp}"])?;
    ensure!(claim.trim() == RO_CLAIM, "the operator PVC must survive the sweep and the class delete: {claim:?}");
    Ok(())
}

#[test]
fn a_missing_volume_grant_hides_the_tool() -> Result<()> {
    let env = Env::start(false)?;
    // (f) vol-c holds the tool grants but no `invoke volume:<class>`: the tool is not offered.
    let c = env.tool("vol-c", &unique("vol-conv"), "vol_touch", &json!({"path": "/data/x"}))?;
    ensure!(c.to_lowercase().contains("unknown tool"), "a tool whose volume is not granted must not be offered: {c:?}");
    ensure!(psql_scalar("SELECT count(*) FROM managed_volume m JOIN \"user\" u ON u.id = m.principal WHERE u.username = 'vol-c'")? == "0", "no volume row for the ungranted user");
    ensure!(live_pvcs("kubeclaw.io/volume=true")?.is_empty(), "no PVC for an ungranted call: {:?}", live_pvcs("kubeclaw.io/volume=true"));
    // The same tool is offered to a user who holds the grant.
    let a = env.tool("vol-a", &unique("vol-conv"), "vol_ls", &json!({"path": "/data"}))?;
    ensure!(!a.to_lowercase().contains("unknown tool"), "the granted user should see the tool: {a:?}");
    Ok(())
}
