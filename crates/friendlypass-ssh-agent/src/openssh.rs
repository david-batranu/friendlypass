//! OpenSSH key format handling for the SSH agent feature.
//!
//! Supported: `ssh-ed25519`, `ssh-rsa` (with SHA-1 / `rsa-sha2-256` /
//! `rsa-sha2-512` agent flags), and `ecdsa-sha2-nistp256` /
//! `ecdsa-sha2-nistp384` private keys in the `-----BEGIN OPENSSH PRIVATE KEY-----`
//! format, both unencrypted and passphrase-protected.

use anyhow::{anyhow, bail, Context, Result};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use signature::SignatureEncoding;

/// ssh-agent sign request flags (draft-miller-ssh-agent §4.5.1).
pub const SSH_AGENT_RSA_SHA2_256: u32 = 2;
pub const SSH_AGENT_RSA_SHA2_512: u32 = 4;

/// Key material held by one served [`SshIdentity`].
#[derive(Clone)]
enum SshKeyKind {
    Ed25519 {
        seed: [u8; 32],
        public: [u8; 32],
    },
    Rsa {
        private: rsa::RsaPrivateKey,
        iqmp: Vec<u8>,
        public_blob: Vec<u8>,
    },
    EcdsaP256 {
        private: p256::ecdsa::SigningKey,
        public_point: Vec<u8>,
        public_blob: Vec<u8>,
    },
    EcdsaP384 {
        private: p384::ecdsa::SigningKey,
        public_point: Vec<u8>,
        public_blob: Vec<u8>,
    },
}

/// An SSH identity served by the agent (Ed25519, RSA, or ECDSA P-256/P-384).
#[derive(Clone)]
pub struct SshIdentity {
    kind: SshKeyKind,
    /// Comment shown by `ssh-add -l` (we use the entry title).
    pub comment: String,
}

impl SshIdentity {
    /// Construct an `ssh-ed25519` identity from its 32-byte seed and public key.
    pub fn ed25519(seed: [u8; 32], public: [u8; 32], comment: impl Into<String>) -> Self {
        SshIdentity {
            kind: SshKeyKind::Ed25519 { seed, public },
            comment: comment.into(),
        }
    }

    /// SSH algorithm name (`"ssh-ed25519"`, `"ssh-rsa"`, `"ecdsa-sha2-nistp256"`, …).
    pub fn key_type(&self) -> &'static str {
        match &self.kind {
            SshKeyKind::Ed25519 { .. } => "ssh-ed25519",
            SshKeyKind::Rsa { .. } => "ssh-rsa",
            SshKeyKind::EcdsaP256 { .. } => "ecdsa-sha2-nistp256",
            SshKeyKind::EcdsaP384 { .. } => "ecdsa-sha2-nistp384",
        }
    }

    /// Raw 32-byte public key when this identity is `ssh-ed25519`.
    pub fn ed25519_public(&self) -> Option<[u8; 32]> {
        match &self.kind {
            SshKeyKind::Ed25519 { public, .. } => Some(*public),
            _ => None,
        }
    }

    /// Raw 32-byte private seed when this identity is `ssh-ed25519`.
    pub fn ed25519_seed(&self) -> Option<[u8; 32]> {
        match &self.kind {
            SshKeyKind::Ed25519 { seed, .. } => Some(*seed),
            _ => None,
        }
    }

    /// The public key blob as sent over the agent protocol.
    pub fn public_blob(&self) -> Vec<u8> {
        match &self.kind {
            SshKeyKind::Ed25519 { public, .. } => {
                let mut blob = Vec::with_capacity(51);
                put_string(&mut blob, b"ssh-ed25519");
                put_string(&mut blob, public);
                blob
            }
            SshKeyKind::Rsa { public_blob, .. }
            | SshKeyKind::EcdsaP256 { public_blob, .. }
            | SshKeyKind::EcdsaP384 { public_blob, .. } => public_blob.clone(),
        }
    }

    /// Sign `data` with default flags (`0`) and return the SSH wire signature.
    pub fn sign(&self, data: &[u8]) -> Vec<u8> {
        self.sign_with_flags(data, 0)
            .expect("signing with a valid key cannot fail")
    }

    /// Sign `data` respecting ssh-agent `flags` (e.g. `SSH_AGENT_RSA_SHA2_256` /
    /// `SSH_AGENT_RSA_SHA2_512`) and return the SSH wire signature blob.
    pub fn sign_with_flags(&self, data: &[u8], flags: u32) -> Result<Vec<u8>> {
        match &self.kind {
            SshKeyKind::Ed25519 { seed, .. } => {
                let sig: Signature = SigningKey::from_bytes(seed).sign(data);
                let mut out = Vec::with_capacity(70);
                put_string(&mut out, b"ssh-ed25519");
                put_string(&mut out, sig.to_bytes().as_slice());
                Ok(out)
            }
            SshKeyKind::Rsa { private, .. } => {
                let mut out = Vec::new();
                if flags & SSH_AGENT_RSA_SHA2_512 != 0 {
                    let signer = rsa::pkcs1v15::SigningKey::<sha2::Sha512>::new(private.clone());
                    let sig = signer.sign(data);
                    put_string(&mut out, b"rsa-sha2-512");
                    put_string(&mut out, &sig.to_bytes());
                } else if flags & SSH_AGENT_RSA_SHA2_256 != 0 {
                    let signer = rsa::pkcs1v15::SigningKey::<sha2::Sha256>::new(private.clone());
                    let sig = signer.sign(data);
                    put_string(&mut out, b"rsa-sha2-256");
                    put_string(&mut out, &sig.to_bytes());
                } else {
                    let signer = rsa::pkcs1v15::SigningKey::<sha1::Sha1>::new(private.clone());
                    let sig = signer.sign(data);
                    put_string(&mut out, b"ssh-rsa");
                    put_string(&mut out, &sig.to_bytes());
                }
                Ok(out)
            }
            SshKeyKind::EcdsaP256 { private, .. } => {
                let sig: p256::ecdsa::Signature = private.sign(data);
                let bytes = sig.to_bytes();
                let (r, s) = bytes.split_at(32);
                let mut inner = Vec::with_capacity(74);
                put_mpint(&mut inner, r);
                put_mpint(&mut inner, s);
                let mut out = Vec::with_capacity(inner.len() + 32);
                put_string(&mut out, b"ecdsa-sha2-nistp256");
                put_string(&mut out, &inner);
                Ok(out)
            }
            SshKeyKind::EcdsaP384 { private, .. } => {
                let sig: p384::ecdsa::Signature = private.sign(data);
                let bytes = sig.to_bytes();
                let (r, s) = bytes.split_at(48);
                let mut inner = Vec::with_capacity(106);
                put_mpint(&mut inner, r);
                put_mpint(&mut inner, s);
                let mut out = Vec::with_capacity(inner.len() + 32);
                put_string(&mut out, b"ecdsa-sha2-nistp384");
                put_string(&mut out, &inner);
                Ok(out)
            }
        }
    }

    /// `ssh-add -l` style fingerprint: `SHA256:<base64-nopad>`.
    pub fn fingerprint_sha256(&self) -> String {
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(self.public_blob());
        B64.encode(digest)
            .trim_end_matches('=')
            .to_string()
    }

    /// The `authorized_keys` / `id_*.pub` one-line form.
    pub fn public_line(&self) -> String {
        format!(
            "{} {} {}\n",
            self.key_type(),
            B64.encode(self.public_blob()),
            self.comment
        )
    }

    /// Encode the body (without length prefix) of an `SSH2_AGENTC_ADD_IDENTITY`
    /// (type 17) message for pushing this key into an external `ssh-agent`
    /// (draft-miller-ssh-agent §4.2).
    pub fn encode_add_identity_body(&self) -> Vec<u8> {
        use rsa::traits::{PrivateKeyParts, PublicKeyParts};
        let mut body = Vec::new();
        body.push(crate::protocol::SSH2_AGENTC_ADD_IDENTITY);
        match &self.kind {
            SshKeyKind::Ed25519 { seed, public } => {
                put_string(&mut body, b"ssh-ed25519");
                put_string(&mut body, public);
                let mut sk = Vec::with_capacity(64);
                sk.extend_from_slice(seed);
                sk.extend_from_slice(public);
                put_string(&mut body, &sk);
            }
            SshKeyKind::Rsa { private, iqmp, .. } => {
                put_string(&mut body, b"ssh-rsa");
                put_mpint(&mut body, &private.n().to_bytes_be());
                put_mpint(&mut body, &private.e().to_bytes_be());
                put_mpint(&mut body, &private.d().to_bytes_be());
                put_mpint(&mut body, iqmp);
                put_mpint(&mut body, &private.primes()[0].to_bytes_be());
                put_mpint(&mut body, &private.primes()[1].to_bytes_be());
            }
            SshKeyKind::EcdsaP256 {
                private,
                public_point,
                ..
            } => {
                put_string(&mut body, b"ecdsa-sha2-nistp256");
                put_string(&mut body, b"nistp256");
                put_string(&mut body, public_point);
                put_mpint(&mut body, &private.to_bytes());
            }
            SshKeyKind::EcdsaP384 {
                private,
                public_point,
                ..
            } => {
                put_string(&mut body, b"ecdsa-sha2-nistp384");
                put_string(&mut body, b"nistp384");
                put_string(&mut body, public_point);
                put_mpint(&mut body, &private.to_bytes());
            }
        }
        put_string(&mut body, self.comment.as_bytes());
        body
    }
}

/// Encode an unsigned big-endian integer as an RFC 4251 SSH `mpint`.
fn put_mpint(out: &mut Vec<u8>, bytes: &[u8]) {
    let trimmed = match bytes.iter().position(|&b| b != 0) {
        Some(idx) => &bytes[idx..],
        None => &[],
    };
    if trimmed.is_empty() {
        put_string(out, &[]);
    } else if trimmed[0] & 0x80 != 0 {
        let mut padded = Vec::with_capacity(trimmed.len() + 1);
        padded.push(0);
        padded.extend_from_slice(trimmed);
        put_string(out, &padded);
    } else {
        put_string(out, trimmed);
    }
}

// ---------------------------------------------------------------------------
// wire primitives (big-endian)
// ---------------------------------------------------------------------------

pub fn put_string(out: &mut Vec<u8>, data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(data);
}

/// A reader over a big-endian SSH wire blob.
pub struct BlobReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> BlobReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        BlobReader { data, pos: 0 }
    }

    pub fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }

    pub fn read_u32(&mut self) -> Result<u32> {
        if self.remaining() < 4 {
            bail!("unexpected end of data reading u32");
        }
        let v = u32::from_be_bytes(self.data[self.pos..self.pos + 4].try_into().unwrap());
        self.pos += 4;
        Ok(v)
    }

    pub fn read_bytes(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.remaining() < n {
            bail!("unexpected end of data reading {n} bytes");
        }
        let out = &self.data[self.pos..self.pos + n];
        self.pos += n;
        Ok(out)
    }

    pub fn read_string(&mut self) -> Result<&'a [u8]> {
        let n = self.read_u32()? as usize;
        self.read_bytes(n).context("string contents")
    }
}

// ---------------------------------------------------------------------------
// public key parsing
// ---------------------------------------------------------------------------

/// Parse a public key blob (`ssh-ed25519` only).
pub fn parse_public_blob(blob: &[u8]) -> Result<([u8; 32], String)> {
    let mut r = BlobReader::new(blob);
    let keytype = r.read_string()?;
    if keytype != b"ssh-ed25519" {
        bail!("unsupported public key type: {}", String::from_utf8_lossy(keytype));
    }
    let pub_bytes = r.read_string()?;
    if pub_bytes.len() != 32 {
        bail!("bad ed25519 public key length: {}", pub_bytes.len());
    }
    let mut public = [0u8; 32];
    public.copy_from_slice(pub_bytes);
    Ok((public, "ssh-ed25519".to_string()))
}

// ---------------------------------------------------------------------------
// private key parsing / writing (unencrypted openssh-key-v1)
// ---------------------------------------------------------------------------

const PRIVATE_KEY_HEADER: &str = "-----BEGIN OPENSSH PRIVATE KEY-----";
const PRIVATE_KEY_FOOTER: &str = "-----END OPENSSH PRIVATE KEY-----";

/// Is this attachment content an OpenSSH private key?
pub fn looks_like_private_key(content: &[u8]) -> bool {
    content.starts_with(PRIVATE_KEY_HEADER.as_bytes())
}

/// Metadata extracted from a private key file (OpenSSH or PEM), without
/// requiring decryption of the private section.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrivateKeyInfo {
    /// Key algorithm name, e.g. `"ssh-ed25519"`, `"ssh-rsa"`, `"ecdsa-sha2-nistp256"`, `"RSA (PEM)"`.
    pub key_type: String,
    /// `true` when the private key is protected by a passphrase.
    pub encrypted: bool,
    /// `SHA256:<base64-nopad>` fingerprint when a public blob is available.
    pub fingerprint: Option<String>,
    /// One-line OpenSSH public key (`<type> <base64>[ <comment>]`) when available.
    pub public_key: Option<String>,
    /// Embedded comment (available for unencrypted OpenSSH keys).
    pub comment: Option<String>,
    /// Whether `friendlypass-ssh-agent` can currently serve this key directly.
    pub agent_supported: bool,
}

/// Compute `SHA256:<base64-nopad>` fingerprint of an SSH wire public-key blob.
pub fn fingerprint_public_blob(pubblob: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(pubblob);
    format!("SHA256:{}", B64.encode(digest).trim_end_matches('='))
}

/// Parse an OpenSSH `.pub` line (`<type> <base64>[ <comment>]`) into
/// `(key_type, fingerprint, comment)`.
pub fn inspect_public_key_line(line: &str) -> Option<(String, String, Option<String>)> {
    let trimmed = line.trim();
    let mut parts = trimmed.splitn(3, char::is_whitespace);
    let key_type = parts.next()?.trim();
    let b64 = parts.next()?.trim();
    if key_type.is_empty() || b64.is_empty() {
        return None;
    }
    let blob = B64.decode(b64.as_bytes()).ok()?;
    let mut r = BlobReader::new(&blob);
    let blob_type = std::str::from_utf8(r.read_string().ok()?).ok()?;
    if blob_type != key_type {
        return None;
    }
    let comment = parts
        .next()
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(str::to_owned);
    Some((key_type.to_owned(), fingerprint_public_blob(&blob), comment))
}

/// Inspect an OpenSSH or PEM private key and extract its type, encryption
/// status, and (for OpenSSH keys) public key and SHA-256 fingerprint.
pub fn inspect_private_key(content: &[u8]) -> Result<PrivateKeyInfo> {
    let text = std::str::from_utf8(content).context("private key is not valid UTF-8")?;
    let trimmed = text.trim();
    if trimmed.starts_with(PRIVATE_KEY_HEADER) {
        if !trimmed.contains(PRIVATE_KEY_FOOTER) {
            bail!("missing OpenSSH private key footer");
        }
        let body = trimmed
            .lines()
            .map(str::trim)
            .filter(|l| {
                !l.is_empty()
                    && !l.starts_with(PRIVATE_KEY_HEADER)
                    && !l.starts_with(PRIVATE_KEY_FOOTER)
            })
            .collect::<Vec<_>>()
            .join("");
        let raw = B64
            .decode(body.as_bytes())
            .map_err(|e| anyhow!("invalid private key base64: {e}"))?;
        let mut r = BlobReader::new(&raw);
        let magic = r.read_bytes(15)?;
        if magic != b"openssh-key-v1\x00" {
            bail!("not an openssh-key-v1 private key");
        }
        let cipher = r.read_string()?;
        let _kdf = r.read_string()?;
        let _kdf_options = r.read_string()?;
        let nkeys = r.read_u32()?;
        if nkeys == 0 {
            bail!("private key contains no keys");
        }
        let pubblob = r.read_string()?;
        let mut pr = BlobReader::new(pubblob);
        let key_type = std::str::from_utf8(pr.read_string()?)
            .context("invalid key type")?
            .to_owned();
        let encrypted = cipher != b"none";
        let fingerprint = fingerprint_public_blob(pubblob);
        let comment = if !encrypted {
            parse_private_key(trimmed.as_bytes(), "")
                .ok()
                .map(|id| id.comment)
                .filter(|c| !c.is_empty())
        } else {
            None
        };
        let pub_b64 = B64.encode(pubblob);
        let public_key = match &comment {
            Some(c) => format!("{key_type} {pub_b64} {c}"),
            None => format!("{key_type} {pub_b64}"),
        };
        let agent_supported = matches!(
            key_type.as_str(),
            "ssh-ed25519" | "ssh-rsa" | "ecdsa-sha2-nistp256" | "ecdsa-sha2-nistp384"
        ) && (encrypted || parse_private_key(trimmed.as_bytes(), "").is_ok());
        return Ok(PrivateKeyInfo {
            key_type,
            encrypted,
            fingerprint: Some(fingerprint),
            public_key: Some(public_key),
            comment,
            agent_supported,
        });
    }

    const PEM_HEADERS: &[(&str, &str, &str)] = &[
        (
            "-----BEGIN RSA PRIVATE KEY-----",
            "-----END RSA PRIVATE KEY-----",
            "RSA (PEM)",
        ),
        (
            "-----BEGIN EC PRIVATE KEY-----",
            "-----END EC PRIVATE KEY-----",
            "ECDSA (PEM)",
        ),
        (
            "-----BEGIN DSA PRIVATE KEY-----",
            "-----END DSA PRIVATE KEY-----",
            "DSA (PEM)",
        ),
        (
            "-----BEGIN PRIVATE KEY-----",
            "-----END PRIVATE KEY-----",
            "PKCS#8 (PEM)",
        ),
        (
            "-----BEGIN ENCRYPTED PRIVATE KEY-----",
            "-----END ENCRYPTED PRIVATE KEY-----",
            "PKCS#8 (PEM)",
        ),
    ];

    for (header, footer, label) in PEM_HEADERS {
        if trimmed.starts_with(header) {
            if !trimmed.contains(footer) {
                bail!("missing PEM private key footer");
            }
            let encrypted =
                header.contains("ENCRYPTED") || trimmed.contains("Proc-Type: 4,ENCRYPTED");
            return Ok(PrivateKeyInfo {
                key_type: (*label).to_owned(),
                encrypted,
                fingerprint: None,
                public_key: None,
                comment: None,
                agent_supported: false,
            });
        }
    }

    bail!("not a recognised OpenSSH or PEM private key")
}

/// Parse an unencrypted OpenSSH private key (`ssh-ed25519`, `ssh-rsa`, or
/// `ecdsa-sha2-nistp256`/`nistp384`).
pub fn parse_private_key(content: &[u8], comment_hint: &str) -> Result<SshIdentity> {
    parse_private_key_with_passphrase(content, None, comment_hint)
}

/// Parse an OpenSSH private key, decrypting passphrase-protected keys with
/// `passphrase` when provided.
pub fn parse_private_key_with_passphrase(
    content: &[u8],
    passphrase: Option<&str>,
    comment_hint: &str,
) -> Result<SshIdentity> {
    let text = std::str::from_utf8(content).context("private key is not valid UTF-8")?;
    let key = ssh_key::PrivateKey::from_openssh(text.trim())
        .map_err(|e| anyhow!("invalid OpenSSH private key: {e}"))?;
    let decrypted = if key.is_encrypted() {
        let Some(pass) = passphrase.filter(|p| !p.is_empty()) else {
            bail!("passphrase-encrypted private key (set the entry's Password field to unlock it)");
        };
        key.decrypt(pass)
            .map_err(|_| anyhow!("could not decrypt private key with the entry's password"))?
    } else {
        key
    };
    identity_from_ssh_key(&decrypted, comment_hint)
}

fn identity_from_ssh_key(
    key: &ssh_key::PrivateKey,
    comment_hint: &str,
) -> Result<SshIdentity> {
    let comment = if key.comment().is_empty() {
        comment_hint.to_owned()
    } else {
        key.comment().to_owned()
    };
    match key.key_data() {
        ssh_key::private::KeypairData::Ed25519(pair) => {
            let seed = pair.private.to_bytes();
            let public = pair.public.0;
            let signing = SigningKey::from_bytes(&seed);
            if signing.verifying_key().as_bytes() != &public {
                bail!("seed does not match the recorded public key");
            }
            Ok(SshIdentity::ed25519(seed, public, comment))
        }
        ssh_key::private::KeypairData::Rsa(pair) => {
            // Build directly from (n, e, d, p, q) rather than `TryFrom<&RsaKeypair>`,
            // because ssh-key 0.6.7 passes `[p, p]` instead of `[p, q]`.
            let n = rsa::BigUint::from_bytes_be(pair.public.n.as_bytes());
            let e = rsa::BigUint::from_bytes_be(pair.public.e.as_bytes());
            let d = rsa::BigUint::from_bytes_be(pair.private.d.as_bytes());
            let p = rsa::BigUint::from_bytes_be(pair.private.p.as_bytes());
            let q = rsa::BigUint::from_bytes_be(pair.private.q.as_bytes());
            let private = rsa::RsaPrivateKey::from_components(n, e, d, vec![p, q])
                .map_err(|e| anyhow!("invalid RSA private key: {e}"))?;
            let iqmp = pair.private.iqmp.as_bytes().to_vec();
            let public_blob = key
                .public_key()
                .to_bytes()
                .map_err(|e| anyhow!("cannot encode RSA public key: {e}"))?;
            Ok(SshIdentity {
                kind: SshKeyKind::Rsa {
                    private,
                    iqmp,
                    public_blob,
                },
                comment,
            })
        }
        ssh_key::private::KeypairData::Ecdsa(ecdsa) => {
            let public_blob = key
                .public_key()
                .to_bytes()
                .map_err(|e| anyhow!("cannot encode ECDSA public key: {e}"))?;
            match ecdsa {
                ssh_key::private::EcdsaKeypair::NistP256 { public, private } => {
                    let signing = p256::ecdsa::SigningKey::from_slice(private.as_slice())
                        .map_err(|e| anyhow!("invalid ECDSA P-256 private key: {e}"))?;
                    Ok(SshIdentity {
                        kind: SshKeyKind::EcdsaP256 {
                            private: signing,
                            public_point: public.as_ref().to_vec(),
                            public_blob,
                        },
                        comment,
                    })
                }
                ssh_key::private::EcdsaKeypair::NistP384 { public, private } => {
                    let signing = p384::ecdsa::SigningKey::from_slice(private.as_slice())
                        .map_err(|e| anyhow!("invalid ECDSA P-384 private key: {e}"))?;
                    Ok(SshIdentity {
                        kind: SshKeyKind::EcdsaP384 {
                            private: signing,
                            public_point: public.as_ref().to_vec(),
                            public_blob,
                        },
                        comment,
                    })
                }
                _ => bail!(
                    "unsupported key type: {} (supported: ssh-ed25519, ssh-rsa, ecdsa-sha2-nistp256/384)",
                    key.algorithm()
                ),
            }
        }
        _ => bail!(
            "unsupported key type: {} (supported: ssh-ed25519, ssh-rsa, ecdsa-sha2-nistp256/384)",
            key.algorithm()
        ),
    }
}

/// Write an unencrypted OpenSSH private key file for an `ssh-ed25519` identity.
pub fn write_private_key(identity: &SshIdentity) -> String {
    let seed = identity.ed25519_seed().expect("write_private_key expects ssh-ed25519");
    let public = identity.ed25519_public().expect("write_private_key expects ssh-ed25519");
    let mut pubblob = Vec::with_capacity(51);
    put_string(&mut pubblob, b"ssh-ed25519");
    put_string(&mut pubblob, &public);

    let mut privsection = Vec::new();
    privsection.extend_from_slice(&0x1234_5678_u32.to_be_bytes()); // checkint
    privsection.extend_from_slice(&0x1234_5678_u32.to_be_bytes());
    put_string(&mut privsection, b"ssh-ed25519");
    put_string(&mut privsection, &public);
    // OpenSSH stores seed || public as the private field.
    let mut priv_field = seed.to_vec();
    priv_field.extend_from_slice(&public);
    put_string(&mut privsection, &priv_field);
    put_string(&mut privsection, identity.comment.as_bytes());
    // padding to a multiple of the block size (8)
    let block = 8;
    let pad = (block - (privsection.len() % block)) % block;
    for i in 1..=pad {
        privsection.push(i as u8);
    }

    let mut raw = Vec::new();
    raw.extend_from_slice(b"openssh-key-v1\x00"); // magic: NOT length-prefixed
    put_string(&mut raw, b"none"); // ciphername
    put_string(&mut raw, b"none"); // kdfname
    put_string(&mut raw, b""); // kdfoptions
    raw.extend_from_slice(&1_u32.to_be_bytes()); // nkeys
    put_string(&mut raw, &pubblob);
    put_string(&mut raw, &privsection);

    let b64 = B64.encode(&raw);
    let mut out = String::new();
    out.push_str(PRIVATE_KEY_HEADER);
    out.push('\n');
    for chunk in b64.as_bytes().chunks(70) {
        out.push_str(std::str::from_utf8(chunk).unwrap());
        out.push('\n');
    }
    out.push_str(PRIVATE_KEY_FOOTER);
    out.push('\n');
    out
}

/// Collect SSH identities from the attachments of a database's entries
/// (KeePassXC-style: any attachment containing an OpenSSH private key).
/// Unsupported key types are skipped and reported.
pub fn collect_identities(db: &keepass::db::Database) -> (Vec<SshIdentity>, Vec<String>) {
    let mut identities = Vec::new();
    let mut skipped = Vec::new();
    for entry in db.iter_all_entries() {
        let title = entry.get("Title").unwrap_or_default().to_string();
        let passphrase = entry.get("Password").filter(|p| !p.is_empty());
        for (_name, attachment) in entry.attachments_named() {
            let content = attachment.data.get().clone();
            if !looks_like_private_key(&content) {
                continue;
            }
            match parse_private_key_with_passphrase(&content, passphrase, &title) {
                Ok(mut identity) => {
                    // Prefer the entry title as the comment (KeePassXC shows
                    // the entry name in `ssh-add -l`).
                    identity.comment = title.clone();
                    identities.push(identity);
                }
                Err(e) => skipped.push(format!("{title}: {e}")),
            }
        }
    }
    (identities, skipped)
}

/// Verify a signature (used by tests and the agent's self-check).
pub fn verify(public: &[u8; 32], data: &[u8], signature: &[u8]) -> bool {
    let Ok(verifying) = VerifyingKey::from_bytes(public) else {
        return false;
    };
    let mut r = BlobReader::new(signature);
    let (Ok(sigtype), Ok(sig)) = (r.read_string(), r.read_string()) else {
        return false;
    };
    if sigtype != b"ssh-ed25519" || sig.len() != 64 {
        return false;
    }
    let sig: Signature = match Signature::from_slice(sig) {
        Ok(s) => s,
        Err(_) => return false,
    };
    verifying.verify(data, &sig).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_identity() -> SshIdentity {
        let signing = SigningKey::from_bytes(&[7u8; 32]);
        let public = signing.verifying_key().as_bytes().to_owned();
        SshIdentity::ed25519([7u8; 32], public, "test entry")
    }

    #[test]
    fn write_then_parse_roundtrip() {
        let identity = test_identity();
        let pem = write_private_key(&identity);
        assert!(looks_like_private_key(pem.as_bytes()));
        let parsed = parse_private_key(pem.as_bytes(), "hint").unwrap();
        assert_eq!(parsed.ed25519_seed(), identity.ed25519_seed());
        assert_eq!(parsed.ed25519_public(), identity.ed25519_public());
        assert_eq!(parsed.comment, "test entry");
    }

    #[test]
    fn public_blob_and_line_roundtrip() {
        let identity = test_identity();
        let blob = identity.public_blob();
        let (public, keytype) = parse_public_blob(&blob).unwrap();
        assert_eq!(Some(public), identity.ed25519_public());
        assert_eq!(keytype, "ssh-ed25519");

        let line = identity.public_line();
        // "ssh-ed25519 <base64> test entry"
        let mut parts = line.split_whitespace();
        assert_eq!(parts.next(), Some("ssh-ed25519"));
        let b64 = parts.next().unwrap();
        assert_eq!(B64.decode(b64).unwrap(), blob);
    }

    #[test]
    fn sign_and_verify() {
        let identity = test_identity();
        let sig = identity.sign(b"hello world");
        let public = identity.ed25519_public().unwrap();
        assert!(verify(&public, b"hello world", &sig));
        assert!(!verify(&public, b"tampered", &sig));
    }

    #[test]
    fn rejects_non_openssh_content() {
        assert!(!looks_like_private_key(b"just some text"));
        assert!(parse_private_key(b"-----BEGIN OPENSSH PRIVATE KEY-----\n!!!\n-----END OPENSSH PRIVATE KEY-----", "h").is_err());
    }

    #[test]
    fn passphrase_protected_ed25519_unlocks_with_entry_password() {
        struct TestRng(u8);
        impl ssh_key::rand_core::RngCore for TestRng {
            fn next_u32(&mut self) -> u32 {
                let mut b = [0u8; 4];
                self.fill_bytes(&mut b);
                u32::from_le_bytes(b)
            }
            fn next_u64(&mut self) -> u64 {
                let mut b = [0u8; 8];
                self.fill_bytes(&mut b);
                u64::from_le_bytes(b)
            }
            fn fill_bytes(&mut self, dest: &mut [u8]) {
                for byte in dest {
                    self.0 = self.0.wrapping_add(17);
                    *byte = self.0;
                }
            }
            fn try_fill_bytes(
                &mut self,
                dest: &mut [u8],
            ) -> std::result::Result<(), ssh_key::rand_core::Error> {
                self.fill_bytes(dest);
                Ok(())
            }
        }
        impl ssh_key::rand_core::CryptoRng for TestRng {}

        let identity = test_identity();
        let plain_pem = write_private_key(&identity);
        let plain_key = ssh_key::PrivateKey::from_openssh(&plain_pem).expect("parse plain");
        let encrypted_pem = plain_key
            .encrypt(&mut TestRng(1), "correct-horse-battery")
            .expect("encrypt")
            .to_openssh(ssh_key::LineEnding::LF)
            .expect("encode")
            .to_string();

        // Missing passphrase fails with an actionable error.
        assert!(parse_private_key(encrypted_pem.as_bytes(), "hint").is_err());
        // Wrong passphrase fails without leaking the passphrase.
        let wrong = parse_private_key_with_passphrase(
            encrypted_pem.as_bytes(),
            Some("wrong-passphrase"),
            "hint",
        );
        let Err(err) = wrong else {
            panic!("wrong passphrase must fail decryption");
        };
        assert!(!err.to_string().contains("wrong-passphrase"));

        // Correct passphrase decrypts and signs identically.
        let unlocked = parse_private_key_with_passphrase(
            encrypted_pem.as_bytes(),
            Some("correct-horse-battery"),
            "hint",
        )
        .expect("decrypt with correct passphrase");
        assert_eq!(unlocked.ed25519_seed(), identity.ed25519_seed());
        assert_eq!(unlocked.ed25519_public(), identity.ed25519_public());
        let sig = unlocked.sign(b"agent challenge");
        assert!(verify(&identity.ed25519_public().unwrap(), b"agent challenge", &sig));

        // `collect_identities` unlocks the attachment using the entry's Password field.
        let mut db = keepass::db::Database::new();
        {
            let mut root = db.root_mut();
            let mut entry = root.add_entry();
            entry.fields.insert(
                "Title".to_owned(),
                keepass::db::Value::unprotected("GitHub SSH Signing Key".to_owned()),
            );
            entry.fields.insert(
                "Password".to_owned(),
                keepass::db::Value::protected("correct-horse-battery".to_owned()),
            );
            entry.add_attachment(
                "id_ed25519".to_owned(),
                keepass::db::Value::unprotected(encrypted_pem.into_bytes()),
            );
        }
        let (identities, skipped) = collect_identities(&db);
        assert!(skipped.is_empty(), "unexpected skipped: {skipped:?}");
        assert_eq!(identities.len(), 1);
        assert_eq!(identities[0].public_blob(), identity.public_blob());
        assert_eq!(identities[0].comment, "GitHub SSH Signing Key");
    }
}
