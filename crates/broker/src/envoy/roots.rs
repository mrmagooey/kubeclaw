//! `kubeclaw-broker write-roots <path>`: the trust bundle Envoy's `tls` and `tls_public` clusters validate upstreams
//! against (spec 5.8, D6): the same roots the Rust plane trusts, plus the operator's `KUBECLAW_DYNAMIC_CA_BUNDLE`.
//!
//! `webpki-roots` ships trust ANCHORS (subject, public key, name constraints), not certificates, and a certificate
//! cannot be rebuilt from them (the CA's signature is not part of an anchor). Envoy's `trusted_ca` needs certificates,
//! so each anchor is written as a minimal certificate that carries exactly the anchor's subject, public key and name
//! constraints, `CA:TRUE`, a validity covering every date, and a placeholder signature. A trust anchor is trusted by
//! identity and key: a verifier never checks a root's own signature (and no verifier here may be configured to), so
//! the placeholder is never evaluated. The unit tests round-trip every anchor through rustls' own anchor extraction.

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use base64::Engine;

/// DER `tag || length || content` (definite length).
fn tlv(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    let n = content.len();
    if n < 0x80 {
        out.push(n as u8);
    } else {
        let be = n.to_be_bytes();
        let sig: Vec<u8> = be.iter().copied().skip_while(|b| *b == 0).collect();
        out.push(0x80 | sig.len() as u8);
        out.extend(sig);
    }
    out.extend_from_slice(content);
    out
}

fn cat(parts: &[&[u8]]) -> Vec<u8> {
    parts.iter().flat_map(|p| p.iter().copied()).collect()
}

/// `ecdsa-with-SHA256`, no parameters. Only a well-formed algorithm identifier; the signature is never verified.
const SIG_ALG: &[u8] = &[
    0x30, 0x0a, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02,
];

/// One extension: `SEQUENCE { oid, critical TRUE, OCTET STRING value }`.
fn critical_extension(oid: &[u8], value: &[u8]) -> Vec<u8> {
    tlv(
        0x30,
        &cat(&[&tlv(0x06, oid), &[0x01, 0x01, 0xff], &tlv(0x04, value)]),
    )
}

/// A certificate for `anchor`: its subject as subject and issuer, its key, its name constraints.
fn certificate_for(index: usize, anchor: &rustls::pki_types::TrustAnchor<'_>) -> Vec<u8> {
    let name = tlv(0x30, anchor.subject.as_ref());
    let spki = tlv(0x30, anchor.subject_public_key_info.as_ref());
    // basicConstraints { cA TRUE }; keyUsage keyCertSign | cRLSign.
    let mut exts = vec![
        critical_extension(&[0x55, 0x1d, 0x13], &[0x30, 0x03, 0x01, 0x01, 0xff]),
        critical_extension(&[0x55, 0x1d, 0x0f], &[0x03, 0x02, 0x01, 0x06]),
    ];
    if let Some(nc) = &anchor.name_constraints {
        // webpki hands out the NameConstraints' contents; the extension value is the whole SEQUENCE.
        exts.push(critical_extension(
            &[0x55, 0x1d, 0x1e],
            &tlv(0x30, nc.as_ref()),
        ));
    }
    let exts: Vec<u8> = exts.concat();
    let serial = tlv(0x02, &cat(&[&[0x01], &(index as u32).to_be_bytes()]));
    let validity = tlv(
        0x30,
        &cat(&[&tlv(0x17, b"700101000000Z"), &tlv(0x18, b"99991231235959Z")]),
    );
    let tbs = tlv(
        0x30,
        &cat(&[
            &tlv(0xa0, &[0x02, 0x01, 0x02]),
            &serial,
            SIG_ALG,
            &name,
            &validity,
            &name,
            &spki,
            &tlv(0xa3, &tlv(0x30, &exts)),
        ]),
    );
    let signature = tlv(0x03, &cat(&[&[0x00], &[0u8; 64]]));
    tlv(0x30, &cat(&[&tbs, SIG_ALG, &signature]))
}

/// The PEM of the certificate synthesized for one trust anchor: what [`bundle`] writes for every webpki root (the
/// carried-item test hands it the anchor of a CA it made, to prove Envoy accepts the synthesis).
pub fn anchor_pem(index: usize, anchor: &rustls::pki_types::TrustAnchor<'_>) -> String {
    pem(&certificate_for(index, anchor))
}

fn pem(der: &[u8]) -> String {
    let b64 = base64::engine::general_purpose::STANDARD.encode(der);
    let mut out = String::from("-----BEGIN CERTIFICATE-----\n");
    for line in b64.as_bytes().chunks(64) {
        out.push_str(std::str::from_utf8(line).expect("base64 is ascii"));
        out.push('\n');
    }
    out.push_str("-----END CERTIFICATE-----\n");
    out
}

/// The DER of every `CERTIFICATE` block in a PEM file. Text outside the blocks is ignored; a block that is not valid
/// base64 is an error.
fn pem_certificates(raw: &[u8]) -> anyhow::Result<Vec<Vec<u8>>> {
    const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
    const END: &str = "-----END CERTIFICATE-----";
    let text =
        std::str::from_utf8(raw).map_err(|_| anyhow::anyhow!("not a PEM file (not UTF-8)"))?;
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find(BEGIN) {
        let body = &rest[start + BEGIN.len()..];
        let end = body
            .find(END)
            .ok_or_else(|| anyhow::anyhow!("a certificate block has no END line"))?;
        let b64: String = body[..end].split_whitespace().collect();
        let der = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|e| anyhow::anyhow!("a certificate block is not valid base64: {e}"))?;
        out.push(der);
        rest = &body[end + END.len()..];
    }
    Ok(out)
}

/// The bundle text: every webpki root, then the certificates of `extra_bundle` (a PEM file's contents).
pub fn bundle(extra_bundle: Option<&[u8]>) -> anyhow::Result<String> {
    let mut out = String::new();
    for (i, anchor) in webpki_roots::TLS_SERVER_ROOTS.iter().enumerate() {
        out.push_str(&anchor_pem(i, anchor));
    }
    if let Some(raw) = extra_bundle {
        let certs = pem_certificates(raw)?;
        if certs.is_empty() {
            anyhow::bail!("contains no certificate");
        }
        for der in certs {
            // The same parse the Rust plane's clients apply: a certificate that is not a usable anchor is refused.
            rustls::RootCertStore::empty()
                .add(rustls::pki_types::CertificateDer::from(der.clone()))
                .map_err(|e| anyhow::anyhow!("unusable certificate: {e}"))?;
            out.push_str(&pem(&der));
        }
    }
    Ok(out)
}

/// Writes the bundle to `path` (mode 0644) through a temp file in the same directory and a rename, so a reader never
/// sees a partial file and a failure leaves nothing behind. `KUBECLAW_DYNAMIC_CA_BUNDLE`, when set, is appended; one
/// that is unreadable or holds no certificate is an error.
pub fn write_roots(path: &Path) -> anyhow::Result<()> {
    let extra = match std::env::var_os("KUBECLAW_DYNAMIC_CA_BUNDLE") {
        None => None,
        Some(p) => {
            let raw = std::fs::read(&p).map_err(|e| {
                anyhow::anyhow!(
                    "reading KUBECLAW_DYNAMIC_CA_BUNDLE at {}: {e}",
                    Path::new(&p).display()
                )
            })?;
            Some((p, raw))
        }
    };
    let text = bundle(extra.as_ref().map(|(_, r)| r.as_slice()))
        .map_err(|e| anyhow::anyhow!("KUBECLAW_DYNAMIC_CA_BUNDLE: {e}"))?;
    let dir = path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let file_name = path
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("write-roots: '{}' has no file name", path.display()))?;
    let tmp = dir.join(format!(
        ".{}.tmp-{}",
        file_name.to_string_lossy(),
        std::process::id()
    ));
    let result = (|| -> std::io::Result<()> {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.set_permissions(std::fs::Permissions::from_mode(0o644))?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if let Err(e) = result {
        let _ = std::fs::remove_file(&tmp);
        anyhow::bail!("writing {}: {e}", path.display());
    }
    println!(
        "wrote {} trust roots to {}",
        text.matches("BEGIN CERTIFICATE").count(),
        path.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `write_roots` reads a process-global env var.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn ders(text: &str) -> Vec<Vec<u8>> {
        pem_certificates(text.as_bytes()).unwrap()
    }

    #[test]
    fn every_webpki_root_round_trips_through_rustls_anchor_extraction() {
        let text = bundle(None).unwrap();
        let certs = ders(&text);
        assert_eq!(certs.len(), webpki_roots::TLS_SERVER_ROOTS.len());
        assert!(certs.len() >= 100, "{}", certs.len());
        let mut constrained = 0;
        for (der, want) in certs.iter().zip(webpki_roots::TLS_SERVER_ROOTS) {
            let der = rustls::pki_types::CertificateDer::from(der.as_slice());
            let mut store = rustls::RootCertStore::empty();
            store.add(der).expect("anchor extraction");
            let got = &store.roots[0];
            assert_eq!(got.subject.as_ref(), want.subject.as_ref());
            assert_eq!(
                got.subject_public_key_info.as_ref(),
                want.subject_public_key_info.as_ref()
            );
            assert_eq!(
                got.name_constraints.as_ref().map(|d| d.as_ref().to_vec()),
                want.name_constraints.as_ref().map(|d| d.as_ref().to_vec())
            );
            constrained += usize::from(want.name_constraints.is_some());
        }
        // The control: the set does carry name-constrained roots, so the equality above is not vacuous.
        assert!(constrained > 0);
    }

    fn set_bundle(path: Option<&Path>) {
        match path {
            Some(p) => std::env::set_var("KUBECLAW_DYNAMIC_CA_BUNDLE", p),
            None => std::env::remove_var("KUBECLAW_DYNAMIC_CA_BUNDLE"),
        }
    }

    fn extra_ca_pem() -> String {
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let key = rcgen::KeyPair::generate().unwrap();
        params.self_signed(&key).unwrap().pem()
    }

    fn leftovers(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect()
    }

    #[test]
    fn write_roots_writes_a_0644_bundle_and_leaves_no_temp_file() {
        let _g = ENV_LOCK.lock().unwrap();
        set_bundle(None);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ca.pem");
        std::fs::write(&path, "old").unwrap();
        write_roots(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(ders(&text).len() >= 100);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644);
        assert_eq!(leftovers(dir.path()), vec!["ca.pem".to_string()]);
    }

    #[test]
    fn write_roots_appends_the_dynamic_ca_bundle() {
        let _g = ENV_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let extra = extra_ca_pem();
        let extra_path = dir.path().join("extra.pem");
        std::fs::write(&extra_path, &extra).unwrap();
        set_bundle(Some(&extra_path));
        let path = dir.path().join("ca.pem");
        let res = write_roots(&path);
        set_bundle(None);
        res.unwrap();
        let certs = ders(&std::fs::read_to_string(&path).unwrap());
        assert_eq!(certs.len(), webpki_roots::TLS_SERVER_ROOTS.len() + 1);
        let want = ders(&extra).pop().unwrap();
        assert_eq!(certs.last().unwrap(), &want);
    }

    #[test]
    fn a_bad_dynamic_bundle_fails_and_writes_nothing() {
        let _g = ENV_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ca.pem");
        // Missing file.
        set_bundle(Some(&dir.path().join("nope.pem")));
        let e = write_roots(&path).unwrap_err().to_string();
        assert!(e.contains("KUBECLAW_DYNAMIC_CA_BUNDLE"), "{e}");
        // Present, but not a certificate.
        let junk = dir.path().join("junk.pem");
        std::fs::write(&junk, "this is not a certificate\n").unwrap();
        set_bundle(Some(&junk));
        let e = write_roots(&path).unwrap_err().to_string();
        set_bundle(None);
        assert!(e.contains("KUBECLAW_DYNAMIC_CA_BUNDLE"), "{e}");
        assert!(!path.exists());
        assert_eq!(leftovers(dir.path()), vec!["junk.pem".to_string()]);
    }

    #[test]
    fn an_unwritable_destination_fails_without_a_partial_file() {
        let _g = ENV_LOCK.lock().unwrap();
        set_bundle(None);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing-dir").join("ca.pem");
        assert!(write_roots(&path).is_err());
        assert!(leftovers(dir.path()).is_empty());
        // A directory is not a file name to replace: the rename fails and the temp file is removed.
        let target = dir.path().join("taken");
        std::fs::create_dir(&target).unwrap();
        assert!(write_roots(&target).is_err());
        assert_eq!(leftovers(dir.path()), vec!["taken".to_string()]);
    }
}
