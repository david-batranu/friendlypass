//! SSH key filesystem discovery, inspection, and KeePass-compatible entry
//! creation.
//!
//! Keys are stored as ordinary KDBX entries so they remain 100% compatible with
//! KeePassXC, KeePass 2, and `friendlypass-ssh-agent`:
//!
//! * the private key is attached to the entry (e.g. `id_ed25519`), which
//!   `friendlypass-ssh-agent` and KeePassXC both scan automatically;
//! * the optional passphrase is stored in the entry's protected `Password`
//!   field (matching KeePassXC's SSH agent convention);
//! * when a public key is available (extracted from an OpenSSH private key or
//!   a sibling `.pub` file), it is stored both as `<name>.pub` attachment and
//!   as a copyable `Public Key` string field alongside `Fingerprint` and
//!   `Key Type`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use friendlypass_ssh_agent::openssh::{
    inspect_private_key, inspect_public_key_line, PrivateKeyInfo,
};
use keepass::db::{fields, Database, EntryId, GroupId, Value};

/// Maximum file size we inspect when scanning `~/.ssh` (private keys are a
/// few hundred bytes to a few kilobytes).
const MAX_KEY_FILE_BYTES: u64 = 64 * 1024;
/// Maximum size of a sibling `.pub` file.
const MAX_PUB_FILE_BYTES: u64 = 16 * 1024;

/// One private key discovered on disk during an `~/.ssh` scan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredSshKey {
    pub path: PathBuf,
    pub file_name: String,
    pub info: PrivateKeyInfo,
    /// Public key line (`<type> <base64>[ <comment>]`), from the OpenSSH
    /// header or a sibling `.pub` file.
    pub public_key_line: Option<String>,
    /// Default entry title (comment when present, otherwise the file name).
    pub suggested_title: String,
}

/// Default per-user SSH directory (`~/.ssh` / `%USERPROFILE%\.ssh`).
pub fn default_ssh_dir() -> Option<PathBuf> {
    friendlypass_browser::native_messaging::user_home().map(|home| home.join(".ssh"))
}

/// Scan `dir` for OpenSSH / PEM private keys. Missing or unreadable
/// directories simply return an empty list.
pub fn scan_ssh_dir(dir: &Path) -> Vec<DiscoveredSshKey> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_KEY_FILE_BYTES {
            continue;
        }
        let Some(file_name) = path.file_name().and_then(|n| n.to_str()).map(str::to_owned) else {
            continue;
        };
        if should_skip_filename(&file_name) {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(mut info) = inspect_private_key(&bytes) else {
            continue;
        };
        let sibling_pub = read_sibling_public_key(&path);
        let public_key_line = merge_public_key(&mut info, sibling_pub);
        let suggested_title = suggest_title(&info, &file_name);
        found.push(DiscoveredSshKey {
            path,
            file_name,
            info,
            public_key_line,
            suggested_title,
        });
    }
    found.sort_by(|a, b| a.file_name.cmp(&b.file_name));
    found
}

/// Load and inspect a single private key file chosen by the user.
pub fn load_key_file(path: &Path) -> Result<(String, String, PrivateKeyInfo, Option<String>)> {
    let meta = std::fs::metadata(path)
        .with_context(|| format!("cannot read {}", path.display()))?;
    if !meta.is_file() {
        bail!("{} is not a regular file", path.display());
    }
    if meta.len() > MAX_KEY_FILE_BYTES {
        bail!("{} is too large to be an SSH private key", path.display());
    }
    let bytes =
        std::fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
    let mut info = inspect_private_key(&bytes)
        .with_context(|| format!("{} is not a valid SSH private key", path.display()))?;
    let text = String::from_utf8(bytes).context("private key is not valid UTF-8")?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .unwrap_or("id_ssh")
        .to_owned();
    let sibling_pub = read_sibling_public_key(path);
    let public_key_line = merge_public_key(&mut info, sibling_pub);
    Ok((file_name, text, info, public_key_line))
}

/// Suggest a default attachment filename for a pasted key based on its type.
pub fn default_attachment_name(key_type: &str) -> &'static str {
    let lower = key_type.to_ascii_lowercase();
    if lower.contains("ed25519") {
        "id_ed25519"
    } else if lower.contains("ecdsa") {
        "id_ecdsa"
    } else if lower.contains("rsa") {
        "id_rsa"
    } else if lower.contains("dsa") {
        "id_dsa"
    } else {
        "id_ssh"
    }
}

/// Suggest an entry title from key metadata and filename.
pub fn suggest_title(info: &PrivateKeyInfo, file_name: &str) -> String {
    if let Some(comment) = info.comment.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
        if !file_name.is_empty() && comment != file_name {
            return format!("{file_name} ({comment})");
        }
        return comment.to_owned();
    }
    if !file_name.is_empty() {
        return file_name.to_owned();
    }
    format!("SSH Key ({})", info.key_type)
}

/// Parameters for creating a KeePass-compatible SSH key entry.
pub struct NewSshKeyParams<'a> {
    pub group: GroupId,
    pub title: &'a str,
    pub attachment_name: &'a str,
    pub private_key: &'a str,
    pub public_key: Option<&'a str>,
    pub passphrase: &'a str,
    pub notes: &'a str,
    pub tags: &'a str,
    pub info: &'a PrivateKeyInfo,
}

/// Create a KeePass/KeePassXC-compatible entry containing the SSH key.
pub fn create_ssh_key_entry(db: &mut Database, params: &NewSshKeyParams<'_>) -> Option<EntryId> {
    let mut group = db.group_mut(params.group)?;
    let mut entry = group.add_entry();

    let mut entry_fields = HashMap::new();
    entry_fields.insert(
        fields::TITLE.to_owned(),
        Value::unprotected(params.title.trim().to_owned()),
    );
    entry_fields.insert(fields::USERNAME.to_owned(), Value::unprotected(String::new()));
    entry_fields.insert(
        fields::PASSWORD.to_owned(),
        Value::protected(params.passphrase.to_owned()),
    );
    entry_fields.insert(fields::URL.to_owned(), Value::unprotected(String::new()));
    entry_fields.insert(
        fields::NOTES.to_owned(),
        Value::unprotected(params.notes.to_owned()),
    );
    if !params.info.key_type.is_empty() {
        entry_fields.insert(
            "Key Type".to_owned(),
            Value::unprotected(params.info.key_type.clone()),
        );
    }
    if let Some(fp) = &params.info.fingerprint {
        entry_fields.insert("Fingerprint".to_owned(), Value::unprotected(fp.clone()));
    }
    let pub_line = params
        .public_key
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| params.info.public_key.as_deref());
    if let Some(pub_key) = pub_line {
        entry_fields.insert(
            "Public Key".to_owned(),
            Value::unprotected(pub_key.to_owned()),
        );
    }

    let tags: Vec<String> = params
        .tags
        .split(',')
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty())
        .collect();

    {
        let e: &mut keepass::db::Entry = &mut entry;
        e.fields = entry_fields;
        e.tags = tags;
    }

    // Standard KeePass Key icon (IconID 0).
    entry.set_icon_builtin(0);

    let att_name = sanitise_attachment_name(params.attachment_name, &params.info.key_type);
    let mut normalized_priv = params.private_key.trim().replace("\r\n", "\n");
    normalized_priv.push('\n');
    entry.add_attachment(att_name.clone(), Value::unprotected(normalized_priv.into_bytes()));

    if let Some(pub_key) = pub_line {
        let mut pub_bytes = pub_key.trim().to_owned();
        pub_bytes.push('\n');
        let pub_name = if att_name.ends_with(".pub") {
            att_name
        } else {
            format!("{att_name}.pub")
        };
        entry.add_attachment(pub_name, Value::unprotected(pub_bytes.into_bytes()));
    }

    Some(entry.id())
}

fn sanitise_attachment_name(raw: &str, key_type: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| !matches!(c, '/' | '\\' | '\0') && !c.is_control())
        .collect();
    if cleaned.is_empty() {
        default_attachment_name(key_type).to_owned()
    } else {
        cleaned
    }
}

fn should_skip_filename(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with('.')
        || lower.starts_with("known_hosts")
        || lower.starts_with("authorized_keys")
        || matches!(lower.as_str(), "config" | "environment" | "rc")
        || lower.ends_with(".pub")
        || lower.ends_with(".old")
        || lower.ends_with(".bak")
        || lower.ends_with(".sock")
        || lower.ends_with(".cert")
        || lower.ends_with(".crt")
        || lower.ends_with(".cer")
        || lower.ends_with(".ppk")
}

fn read_sibling_public_key(private_path: &Path) -> Option<String> {
    let mut pub_os = private_path.as_os_str().to_os_string();
    pub_os.push(".pub");
    let pub_path = PathBuf::from(pub_os);
    let meta = std::fs::metadata(&pub_path).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_PUB_FILE_BYTES {
        return None;
    }
    let text = std::fs::read_to_string(&pub_path).ok()?;
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_owned)
}

fn merge_public_key(info: &mut PrivateKeyInfo, sibling_pub: Option<String>) -> Option<String> {
    if let Some(line) = sibling_pub {
        if let Some((pub_type, fp, comment)) = inspect_public_key_line(&line) {
            if info.fingerprint.is_none() {
                info.fingerprint = Some(fp);
            }
            if info.comment.is_none() {
                info.comment = comment;
            }
            if info.key_type.ends_with("(PEM)") {
                info.key_type = pub_type;
            }
            info.public_key = Some(line.clone());
            return Some(line);
        }
    }
    info.public_key.clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;
    use friendlypass_ssh_agent::openssh::{collect_identities, write_private_key, SshIdentity};

    fn sample_ed25519(comment: &str) -> (String, String, SshIdentity) {
        let signing = SigningKey::from_bytes(&[42u8; 32]);
        let public = signing.verifying_key().as_bytes().to_owned();
        let identity = SshIdentity {
            seed: [42u8; 32],
            public,
            comment: comment.to_owned(),
        };
        let priv_pem = write_private_key(&identity);
        let pub_line = identity.public_line();
        (priv_pem, pub_line, identity)
    }

    #[test]
    fn scan_ssh_dir_discovers_private_keys_and_ignores_non_keys() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (priv_pem, pub_line, identity) = sample_ed25519("alice@work");

        std::fs::write(dir.path().join("id_ed25519"), &priv_pem).unwrap();
        std::fs::write(dir.path().join("id_ed25519.pub"), &pub_line).unwrap();
        std::fs::write(dir.path().join("known_hosts"), "github.com ssh-ed25519 AAAA\n").unwrap();
        std::fs::write(dir.path().join("config"), "Host *\n  AddKeysToAgent yes\n").unwrap();
        std::fs::write(dir.path().join("notes.txt"), "not a key").unwrap();

        // Also drop a PEM RSA key with a companion .pub.
        let pem_rsa = "-----BEGIN RSA PRIVATE KEY-----\nProc-Type: 4,ENCRYPTED\nMIIEowIBAAKCAQEA\n-----END RSA PRIVATE KEY-----\n";
        std::fs::write(dir.path().join("id_legacy"), pem_rsa).unwrap();

        let keys = scan_ssh_dir(dir.path());
        assert_eq!(keys.len(), 2);

        assert_eq!(keys[0].file_name, "id_ed25519");
        assert_eq!(keys[0].info.key_type, "ssh-ed25519");
        assert!(!keys[0].info.encrypted);
        assert!(keys[0].info.agent_supported);
        assert_eq!(
            keys[0].info.fingerprint.as_deref(),
            Some(format!("SHA256:{}", identity.fingerprint_sha256()).as_str())
        );
        assert_eq!(keys[0].suggested_title, "id_ed25519 (alice@work)");
        assert_eq!(keys[0].public_key_line.as_deref(), Some(pub_line.trim()));

        assert_eq!(keys[1].file_name, "id_legacy");
        assert_eq!(keys[1].info.key_type, "RSA (PEM)");
        assert!(keys[1].info.encrypted);
        assert!(!keys[1].info.agent_supported);
        assert_eq!(keys[1].suggested_title, "id_legacy");
    }

    #[test]
    fn created_ssh_key_entry_is_keepass_compatible_and_served_by_ssh_agent() {
        let (priv_pem, pub_line, identity) = sample_ed25519("deploy@prod");
        let info = inspect_private_key(priv_pem.as_bytes()).expect("inspect");

        let mut db = Database::new();
        let root = db.root().id();
        let id = create_ssh_key_entry(
            &mut db,
            &NewSshKeyParams {
                group: root,
                title: "Production Deploy Key",
                attachment_name: "id_ed25519",
                private_key: &priv_pem,
                public_key: Some(pub_line.trim()),
                passphrase: "",
                notes: "Prod server access",
                tags: "SSH, production",
                info: &info,
            },
        )
        .expect("entry created");

        let entry = db.entry(id).expect("entry exists");
        assert_eq!(entry.get(fields::TITLE), Some("Production Deploy Key"));
        assert_eq!(entry.get(fields::NOTES), Some("Prod server access"));
        assert_eq!(entry.get("Key Type"), Some("ssh-ed25519"));
        assert_eq!(
            entry.get("Fingerprint"),
            Some(format!("SHA256:{}", identity.fingerprint_sha256()).as_str())
        );
        assert_eq!(entry.get("Public Key"), Some(pub_line.trim()));
        assert_eq!(entry.tags, vec!["SSH".to_owned(), "production".to_owned()]);
        assert!(entry.attachments_named().any(|(n, _)| n == "id_ed25519"));
        assert!(entry.attachments_named().any(|(n, _)| n == "id_ed25519.pub"));

        // `friendlypass-ssh-agent` must immediately discover and serve the key.
        let (identities, skipped) = collect_identities(&db);
        assert!(skipped.is_empty(), "unexpected skipped: {skipped:?}");
        assert_eq!(identities.len(), 1);
        assert_eq!(identities[0].public, identity.public);
        assert_eq!(identities[0].comment, "Production Deploy Key");
    }
}
