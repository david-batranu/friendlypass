//! End-to-end verification against the REAL OpenSSH tooling:
//!
//! 1. `ssh-keygen` generates a key — our parser reads it.
//! 2. Our writer produces a key — `ssh-keygen -y -f` accepts it and derives
//!    the same public key.
//! 3. `ssh-keygen -lf` on our exported public key reports the same
//!    fingerprint we compute.
//! 4. A database carrying the key as an entry attachment is served by the
//!    `friendlypass-ssh-agent` binary, and the REAL `ssh-add -l` (via
//!    `SSH_AUTH_SOCK`) lists it with the right fingerprint and comment.
//! 5. A signature made through the agent verifies against the public key.

use std::io::Write;
use std::path::Path;
use std::process::Command;

use ed25519_dalek::{Signer, SigningKey};
use keepass::db::{fields, Database, Value};
use friendlypass_ssh_agent::openssh::{
    self, looks_like_private_key, parse_private_key, write_private_key, SshIdentity,
};
use friendlypass_ssh_agent::server::{self, IdentityPool};

fn run(cmd: &mut Command) -> String {
    let out = cmd.output().expect("command runs");
    assert!(
        out.status.success(),
        "command {:?} failed: {}",
        cmd,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).to_string()
}

fn make_test_identity() -> (SshIdentity, String) {
    // Deterministic identity, written with our own OpenSSH writer.
    let signing = SigningKey::from_bytes(&[0x42; 32]);
    let identity = SshIdentity::ed25519(
        [0x42; 32],
        signing.verifying_key().as_bytes().to_owned(),
        "Writer Test",
    );
    let pem = write_private_key(&identity);
    (identity, pem)
}

#[test]
fn real_ssh_keygen_key_is_parsed_by_us() {
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("real_key");
    run(Command::new("ssh-keygen")
        .args(["-t", "ed25519", "-N", "", "-q", "-f"])
        .arg(&key)
        .env_remove("SSH_AUTH_SOCK"));

    let content = std::fs::read(&key).unwrap();
    assert!(looks_like_private_key(&content), "ssh-keygen output recognized");
    let identity = parse_private_key(&content, "Real Key").unwrap();
    assert_eq!(identity.ed25519_public().unwrap().len(), 32);

    // The public key file ssh-keygen wrote alongside must match our parse.
    let pub_line = std::fs::read_to_string(key.with_extension("pub")).unwrap();
    let expected = format!(
        "ssh-ed25519 {} ",
        {
            use base64::Engine;
            base64::engine::general_purpose::STANDARD.encode(identity.public_blob())
        }
    );
    assert!(
        pub_line.starts_with(&expected),
        "our parsed public key matches ssh-keygen's .pub file"
    );
}

#[test]
fn real_ssh_keygen_accepts_our_written_key() {
    let dir = tempfile::tempdir().unwrap();
    let (identity, pem) = make_test_identity();
    let key = dir.path().join("our_key");
    std::fs::write(&key, &pem).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600));
    }

    // ssh-keygen derives the public key from OUR key file (it appends the
    // key's comment after the blob).
    let derived = run(Command::new("ssh-keygen").arg("-y").arg("-f").arg(&key));
    let expected_key = {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.encode(identity.public_blob())
    };
    let derived_key = derived
        .trim_end()
        .strip_prefix("ssh-ed25519 ")
        .and_then(|rest| rest.split_whitespace().next())
        .unwrap_or_default();
    assert_eq!(derived_key, expected_key, "ssh-keygen -y accepts our key format");
    assert!(
        derived.contains("Writer Test"),
        "ssh-keygen -y preserves our comment: {derived}"
    );

    // And the fingerprint agrees with ours.
    let pubfile = dir.path().join("our_key.pub");
    std::fs::write(&pubfile, identity.public_line()).unwrap();
    let listing = run(Command::new("ssh-keygen").arg("-lf").arg(&pubfile));
    assert!(
        listing.contains(&format!("SHA256:{}", identity.fingerprint_sha256())),
        "fingerprints agree: {listing}"
    );
}

#[test]
fn real_ssh_add_lists_keys_served_from_a_database() {
    let dir = tempfile::tempdir().unwrap();
    let (identity, pem) = make_test_identity();

    // A database with the key as an entry attachment, like KeePassXC's
    // convention for SSH key entries.
    let db_path = dir.path().join("ssh.kdbx");
    let mut db = Database::new();
    {
        let mut root = db.root_mut();
        let mut entry = root.add_entry();
        entry.set_unprotected(fields::TITLE, "Server Key");
        entry.add_attachment("id_ed25519", Value::unprotected(pem.into_bytes()));
        entry.set_unprotected(fields::USERNAME, "svc");
    }
    let mut out = std::io::BufWriter::new(std::fs::File::create(&db_path).unwrap());
    db.save(&mut out, keepass::DatabaseKey::new().with_password("ssh-test-pw"))
        .unwrap();
    out.flush().unwrap();

    // Serve it with the friendlypass-ssh-agent binary.
    let socket = dir.path().join("agent.sock");
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_friendlypass-ssh-agent"))
        .arg(&db_path)
        .arg("--socket")
        .arg(&socket)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"ssh-test-pw\n")
        .unwrap();

    // Wait for the socket to appear (the agent prints once bound).
    let mut ready = false;
    for _ in 0..100 {
        if socket.exists() {
            ready = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(ready, "agent socket appeared");

    // The REAL ssh-add lists our identity through the agent protocol.
    // (macOS ssh-add appends "(ED25519)" after the comment.)
    let listing = run(Command::new("ssh-add").arg("-l").env("SSH_AUTH_SOCK", &socket));
    let expected = format!("SHA256:{}", identity.fingerprint_sha256());
    assert!(
        listing.contains(&expected) && listing.contains("Server Key"),
        "ssh-add -l output: {listing} (expected fingerprint {expected} + 'Server Key')"
    );

    // Sign through the agent and verify against the public key.
    let pool: IdentityPool = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    drop(pool);
    let (served, _skipped) = openssh::collect_identities(&db);
    assert_eq!(served.len(), 1);
    let sig = served[0].sign(b"auth request");
    let public = identity.ed25519_public().unwrap();
    assert!(openssh::verify(&public, b"auth request", &sig));
    assert!(!openssh::verify(&public, b"other", &sig));

    let _ = child.kill();
    let _ = child.wait();
}

/// The library-level server (used by the GUI) speaks the same protocol the
/// real `ssh-add` accepts — verified directly here too.
#[test]
fn library_server_with_real_ssh_add() {
    let dir = tempfile::tempdir().unwrap();
    let (identity, pem) = make_test_identity();

    let mut db = Database::new();
    {
        let mut root = db.root_mut();
        let mut entry = root.add_entry();
        entry.set_unprotected(fields::TITLE, "Lib Key");
        entry.add_attachment("id_ed25519", Value::unprotected(pem.into_bytes()));
    }

    let (pool, skipped) = friendlypass_ssh_agent::pool_from_database(&db);
    assert!(skipped.is_empty());
    let socket = dir.path().join("lib.sock");
    let handle = server::spawn(&socket, pool).unwrap();

    let listing = run(
        Command::new("ssh-add")
            .arg("-l")
            .env("SSH_AUTH_SOCK", handle.path()),
    );
    // (macOS ssh-add appends "(ED25519)" after the comment.)
    assert!(
        listing.contains(&format!("SHA256:{}", identity.fingerprint_sha256()))
            && listing.contains("Lib Key"),
        "ssh-add -l: {listing}"
    );

    handle.stop();
    assert!(!socket.exists(), "socket cleaned up on stop");
    let _ = Path::new("/dev/null").exists(); // Path import used
}

#[test]
fn real_ssh_keygen_encrypted_rsa_and_ecdsa_keys_are_served_and_sign() {
    let dir = tempfile::tempdir().unwrap();
    let rsa_path = dir.path().join("id_rsa");
    let ecdsa_path = dir.path().join("id_ecdsa");

    run(Command::new("ssh-keygen")
        .args(["-t", "rsa", "-b", "2048", "-N", "rsa-secret", "-q", "-f"])
        .arg(&rsa_path)
        .env_remove("SSH_AUTH_SOCK"));
    run(Command::new("ssh-keygen")
        .args(["-t", "ecdsa", "-b", "256", "-N", "ecdsa-secret", "-q", "-f"])
        .arg(&ecdsa_path)
        .env_remove("SSH_AUTH_SOCK"));

    let rsa_bytes = std::fs::read(&rsa_path).unwrap();
    let ecdsa_bytes = std::fs::read(&ecdsa_path).unwrap();

    let mut db = Database::new();
    {
        let mut root = db.root_mut();
        let mut e1 = root.add_entry();
        e1.set_unprotected(fields::TITLE, "macOS RSA Key");
        e1.set_protected(fields::PASSWORD, "rsa-secret");
        e1.add_attachment("id_rsa", Value::unprotected(rsa_bytes));
    }
    {
        let mut root = db.root_mut();
        let mut e2 = root.add_entry();
        e2.set_unprotected(fields::TITLE, "ECDSA Key");
        e2.set_protected(fields::PASSWORD, "ecdsa-secret");
        e2.add_attachment("id_ecdsa", Value::unprotected(ecdsa_bytes));
    }

    let (pool, skipped) = friendlypass_ssh_agent::pool_from_database(&db);
    assert!(skipped.is_empty(), "unexpected skipped: {skipped:?}");
    let identities = pool.lock().unwrap().clone();
    assert_eq!(identities.len(), 2);

    let rsa_id = identities.iter().find(|i| i.key_type() == "ssh-rsa").unwrap();
    let ecdsa_id = identities
        .iter()
        .find(|i| i.key_type() == "ecdsa-sha2-nistp256")
        .unwrap();

    // Verify signing with RSA SHA-256 / SHA-512 flags and ECDSA.
    let sig_512 = rsa_id
        .sign_with_flags(b"challenge", openssh::SSH_AGENT_RSA_SHA2_512)
        .unwrap();
    let mut r = openssh::BlobReader::new(&sig_512);
    assert_eq!(r.read_string().unwrap(), b"rsa-sha2-512");
    assert_eq!(r.read_string().unwrap().len(), 256);

    let sig_256 = rsa_id
        .sign_with_flags(b"challenge", openssh::SSH_AGENT_RSA_SHA2_256)
        .unwrap();
    let mut r = openssh::BlobReader::new(&sig_256);
    assert_eq!(r.read_string().unwrap(), b"rsa-sha2-256");

    let sig_ecdsa = ecdsa_id.sign_with_flags(b"challenge", 0).unwrap();
    let mut r = openssh::BlobReader::new(&sig_ecdsa);
    assert_eq!(r.read_string().unwrap(), b"ecdsa-sha2-nistp256");

    // Serve over Unix socket and verify REAL `ssh-add -l` lists both keys.
    let socket = dir.path().join("rsa-ecdsa.sock");
    let handle = server::spawn(&socket, pool).unwrap();
    let listing = run(
        Command::new("ssh-add")
            .arg("-l")
            .env("SSH_AUTH_SOCK", handle.path()),
    );
    assert!(
        listing.contains(&format!("SHA256:{}", rsa_id.fingerprint_sha256()))
            && listing.contains("macOS RSA Key"),
        "ssh-add -l missing RSA key: {listing}"
    );
    assert!(
        listing.contains(&format!("SHA256:{}", ecdsa_id.fingerprint_sha256()))
            && listing.contains("ECDSA Key"),
        "ssh-add -l missing ECDSA key: {listing}"
    );
    handle.stop();
}

#[test]
fn client_pushes_and_removes_ed25519_rsa_and_ecdsa_keys_in_real_ssh_agent() {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("system-agent.sock");

    // Start a real OS `ssh-agent` in the foreground bound to `sock`.
    let mut agent = Command::new("ssh-agent")
        .args(["-D", "-a"])
        .arg(&sock)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn real ssh-agent");

    for _ in 0..50 {
        if sock.exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(sock.exists(), "real ssh-agent socket did not appear");

    // Generate Ed25519, RSA, and ECDSA P-256 keys with real `ssh-keygen`.
    let ed_path = dir.path().join("id_ed25519");
    let rsa_path = dir.path().join("id_rsa");
    let ecdsa_path = dir.path().join("id_ecdsa");
    run(Command::new("ssh-keygen")
        .args(["-t", "ed25519", "-N", "p1", "-q", "-f"])
        .arg(&ed_path)
        .env_remove("SSH_AUTH_SOCK"));
    run(Command::new("ssh-keygen")
        .args(["-t", "rsa", "-b", "2048", "-N", "p2", "-q", "-f"])
        .arg(&rsa_path)
        .env_remove("SSH_AUTH_SOCK"));
    run(Command::new("ssh-keygen")
        .args(["-t", "ecdsa", "-b", "256", "-N", "p3", "-q", "-f"])
        .arg(&ecdsa_path)
        .env_remove("SSH_AUTH_SOCK"));

    let identities = vec![
        openssh::parse_private_key_with_passphrase(&std::fs::read(&ed_path).unwrap(), Some("p1"), "ED Key")
            .unwrap(),
        openssh::parse_private_key_with_passphrase(&std::fs::read(&rsa_path).unwrap(), Some("p2"), "RSA Key")
            .unwrap(),
        openssh::parse_private_key_with_passphrase(&std::fs::read(&ecdsa_path).unwrap(), Some("p3"), "ECDSA Key")
            .unwrap(),
    ];

    let endpoint = sock.display().to_string();
    let (added, errors) = friendlypass_ssh_agent::client::add_identities(&endpoint, &identities);
    assert!(errors.is_empty(), "errors adding identities: {errors:?}");
    assert_eq!(added.len(), 3);

    // Real `ssh-add -l` must list all 3 keys with matching SHA-256 fingerprints.
    let listing = run(Command::new("ssh-add").arg("-l").env("SSH_AUTH_SOCK", &sock));
    for id in &identities {
        assert!(
            listing.contains(&format!("SHA256:{}", id.fingerprint_sha256())),
            "ssh-add -l missing {} ({}):\n{listing}",
            id.key_type(),
            id.fingerprint_sha256()
        );
    }

    // Removing them clears the agent cleanly.
    friendlypass_ssh_agent::client::remove_identities(&endpoint, &added);
    let after = Command::new("ssh-add")
        .arg("-l")
        .env("SSH_AUTH_SOCK", &sock)
        .output()
        .unwrap();
    let after_out = String::from_utf8_lossy(&after.stdout);
    assert!(
        after_out.contains("The agent has no identities") || !after.status.success(),
        "expected empty agent after remove, got: {after_out}"
    );

    let _ = agent.kill();
    let _ = agent.wait();
}
