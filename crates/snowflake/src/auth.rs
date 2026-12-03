//! Where to send requests and how to authenticate them: account identifiers, programmatic access tokens
//! and key-pair JWTs.

use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use parking_lot::Mutex;
use rsa::RsaPrivateKey;
use rsa::pkcs1::DecodeRsaPrivateKey;
use rsa::pkcs1v15::SigningKey;
use rsa::pkcs8::{DecodePrivateKey, EncodePublicKey};
use rsa::signature::{SignatureEncoding, Signer};
use sha2::{Digest, Sha256};

const SUFFIX: &str = ".snowflakecomputing.com";

/// A JWT is valid for at most an hour; ask for a little less and renew well before it runs out.
const JWT_LIFETIME_SECS: u64 = 59 * 60;
const JWT_RENEW_BEFORE_SECS: u64 = 5 * 60;

/// The account identifier as typed: `myorg-myaccount`, `xy12345.us-east-2.aws`, a host name or a URL.
/// Returns the identifier without the `.snowflakecomputing.com` suffix or scheme.
pub fn account_identifier(raw: &str) -> String {
    let mut s = raw.trim();
    if let Some(i) = s.find("://") {
        s = &s[i + 3..];
    }
    if let Some(i) = s.find(['/', '?']) {
        s = &s[..i];
    }
    // A port is never part of an account.
    if let Some(i) = s.rfind(':') {
        s = &s[..i];
    }
    let lower = s.to_ascii_lowercase();
    if lower.ends_with(SUFFIX) { s[..s.len() - SUFFIX.len()].to_string() } else { s.to_string() }
}

/// `https://<account>.snowflakecomputing.com`, or the override (private link, tests) when one is given.
pub fn base_url(account: &str, url_override: &str) -> anyhow::Result<String> {
    let o = url_override.trim().trim_end_matches('/');
    if !o.is_empty() {
        return Ok(if o.contains("://") { o.to_string() } else { format!("https://{o}") });
    }
    let acct = account_identifier(account);
    if acct.is_empty() {
        bail!("No Snowflake account identifier: set the account, e.g. myorg-myaccount");
    }
    // Underscores are not valid in host names; Snowflake serves the same account with hyphens.
    Ok(format!("https://{}{SUFFIX}", acct.to_ascii_lowercase().replace('_', "-")))
}

/// The account part of a key-pair JWT's `iss` and `sub`, following Snowflake's rule: drop the region and
/// cloud (`xy12345.us-east-2.aws` → `XY12345`), or for a `.global` (replication) identifier keep what precedes
/// the first hyphen; upper case.
pub fn jwt_account(raw: &str) -> String {
    let acct = account_identifier(raw);
    let cut = if acct.contains(".global") { acct.find('-') } else { acct.find('.') };
    let acct = match cut {
        Some(i) if i > 0 => &acct[..i],
        _ => acct.as_str(),
    };
    acct.to_ascii_uppercase()
}

/// Reads an RSA private key: PKCS#8 PEM (encrypted or not), PKCS#1 PEM, or PKCS#8 DER.
pub fn load_private_key(bytes: &[u8], passphrase: Option<&str>) -> anyhow::Result<RsaPrivateKey> {
    let text = std::str::from_utf8(bytes).ok().map(str::trim);
    match text {
        Some(pem) if pem.contains("-----BEGIN ENCRYPTED PRIVATE KEY-----") => {
            let pass = passphrase.filter(|p| !p.is_empty()).context(
                "The private key is encrypted: enter its passphrase (Snowflake key pairs made with `openssl pkcs8 -topk8 -v2 …`)",
            )?;
            RsaPrivateKey::from_pkcs8_encrypted_pem(pem, pass.as_bytes())
                .map_err(|e| anyhow::anyhow!("Cannot decrypt the private key (wrong passphrase?): {e}"))
        }
        Some(pem) if pem.contains("-----BEGIN PRIVATE KEY-----") => {
            RsaPrivateKey::from_pkcs8_pem(pem).map_err(|e| anyhow::anyhow!("Invalid PKCS#8 private key: {e}"))
        }
        Some(pem) if pem.contains("-----BEGIN RSA PRIVATE KEY-----") => {
            if pem.contains("ENCRYPTED") {
                bail!(
                    "Encrypted PKCS#1 keys are not supported; convert the key with `openssl pkcs8 -topk8 -v2 aes256 -in key.pem -out rsa_key.p8`"
                );
            }
            RsaPrivateKey::from_pkcs1_pem(pem).map_err(|e| anyhow::anyhow!("Invalid PKCS#1 private key: {e}"))
        }
        _ => {
            if let Some(pass) = passphrase.filter(|p| !p.is_empty())
                && let Ok(k) = RsaPrivateKey::from_pkcs8_encrypted_der(bytes, pass.as_bytes())
            {
                return Ok(k);
            }
            RsaPrivateKey::from_pkcs8_der(bytes)
                .map_err(|_| anyhow::anyhow!("The private key file is not a PEM or DER RSA private key"))
        }
    }
}

/// `SHA256:<base64 of the SHA-256 of the public key's SubjectPublicKeyInfo DER>`, as Snowflake shows it in
/// `DESC USER … RSA_PUBLIC_KEY_FP`.
pub fn public_key_fingerprint(key: &RsaPrivateKey) -> anyhow::Result<String> {
    let der = key.to_public_key().to_public_key_der().map_err(|e| anyhow::anyhow!("public key: {e}"))?;
    Ok(format!("SHA256:{}", STANDARD.encode(Sha256::digest(der.as_bytes()))))
}

/// Signs `ACCOUNT.USER` JWTs for KEYPAIR_JWT authentication.
pub struct KeyPairAuth {
    key: SigningKey<Sha256>,
    issuer: String,
    subject: String,
    cache: Mutex<Option<(String, u64)>>,
}

impl KeyPairAuth {
    pub fn new(key: RsaPrivateKey, account: &str, user: &str) -> anyhow::Result<Self> {
        let fp = public_key_fingerprint(&key)?;
        let qualified = format!("{}.{}", jwt_account(account), user.trim().to_ascii_uppercase());
        Ok(KeyPairAuth {
            key: SigningKey::<Sha256>::new(key),
            issuer: format!("{qualified}.{fp}"),
            subject: qualified,
            cache: Mutex::new(None),
        })
    }

    pub fn issuer(&self) -> &str {
        &self.issuer
    }

    #[cfg(test)]
    pub fn subject(&self) -> &str {
        &self.subject
    }

    /// A JWT issued at `now` (Unix seconds).
    pub fn sign_at(&self, now: u64) -> String {
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
        let payload = serde_json::json!({
            "iss": self.issuer,
            "sub": self.subject,
            "iat": now,
            "exp": now + JWT_LIFETIME_SECS,
        });
        let payload = URL_SAFE_NO_PAD.encode(payload.to_string());
        let input = format!("{header}.{payload}");
        let sig = self.key.sign(input.as_bytes());
        format!("{input}.{}", URL_SAFE_NO_PAD.encode(sig.to_bytes()))
    }

    /// The current token, renewed when it has less than five minutes left.
    pub fn token(&self) -> String {
        let now = unix_now();
        let mut cache = self.cache.lock();
        if let Some((tok, exp)) = cache.as_ref()
            && now + JWT_RENEW_BEFORE_SECS < *exp
        {
            return tok.clone();
        }
        let tok = self.sign_at(now);
        *cache = Some((tok.clone(), now + JWT_LIFETIME_SECS));
        tok
    }
}

pub fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// How requests authenticate.
pub enum Auth {
    /// A programmatic access token (or an OAuth access token), sent as is.
    Bearer {
        token: String,
        kind: &'static str,
    },
    KeyPair(Box<KeyPairAuth>),
}

impl Auth {
    /// `Authorization` value and `X-Snowflake-Authorization-Token-Type`.
    pub fn header(&self) -> (String, &'static str) {
        match self {
            Auth::Bearer { token, kind } => (format!("Bearer {token}"), kind),
            Auth::KeyPair(k) => (format!("Bearer {}", k.token()), "KEYPAIR_JWT"),
        }
    }

    /// How the connection authenticates, for the connection details.
    pub fn label(&self) -> String {
        match self {
            Auth::Bearer { kind: "OAUTH", .. } => "OAuth token".into(),
            Auth::Bearer { .. } => "Programmatic access token".into(),
            Auth::KeyPair(k) => match k.issuer().split_once(".SHA256:") {
                Some((_, fp)) => format!("Key pair (SHA256:{fp})"),
                None => "Key pair".into(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsa::pkcs1v15::{Signature, VerifyingKey};
    use rsa::pkcs8::{EncodePrivateKey, LineEnding};
    use rsa::signature::Verifier;

    fn key() -> RsaPrivateKey {
        RsaPrivateKey::new(&mut rand::thread_rng(), 2048).unwrap()
    }

    #[test]
    fn account_rules() {
        assert_eq!(account_identifier("myorg-myaccount"), "myorg-myaccount");
        assert_eq!(account_identifier("https://MyOrg-MyAcct.snowflakecomputing.com/"), "MyOrg-MyAcct");
        assert_eq!(account_identifier("xy12345.us-east-2.aws.snowflakecomputing.com:443"), "xy12345.us-east-2.aws");
        assert_eq!(jwt_account("myorg-myaccount"), "MYORG-MYACCOUNT");
        assert_eq!(jwt_account("xy12345.us-east-2.aws"), "XY12345");
        assert_eq!(jwt_account("xy12345.eu-west-1"), "XY12345");
        assert_eq!(jwt_account("myorg-myacct.global"), "MYORG");
        assert_eq!(jwt_account("https://abc123.snowflakecomputing.com"), "ABC123");
        assert_eq!(base_url("MyOrg-My_Acct", "").unwrap(), "https://myorg-my-acct.snowflakecomputing.com");
        assert_eq!(
            base_url("xy12345.us-east-2.aws", "").unwrap(),
            "https://xy12345.us-east-2.aws.snowflakecomputing.com"
        );
        assert_eq!(base_url("x", "http://127.0.0.1:9000/").unwrap(), "http://127.0.0.1:9000");
        assert_eq!(
            base_url("x", "acct.privatelink.snowflakecomputing.com").unwrap(),
            "https://acct.privatelink.snowflakecomputing.com"
        );
        assert!(base_url("", "").is_err());
    }

    #[test]
    fn jwt_is_signed_and_verifiable() {
        let k = key();
        let public = k.to_public_key();
        let auth = KeyPairAuth::new(k, "xy12345.us-east-2.aws", "jsmith").unwrap();
        assert!(auth.issuer().starts_with("XY12345.JSMITH.SHA256:"));
        assert_eq!(auth.subject(), "XY12345.JSMITH");
        let tok = auth.sign_at(1_700_000_000);
        let parts: Vec<&str> = tok.split('.').collect();
        assert_eq!(parts.len(), 3);
        let header: serde_json::Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[0]).unwrap()).unwrap();
        assert_eq!(header["alg"], "RS256");
        let claims: serde_json::Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
        assert_eq!(claims["sub"], "XY12345.JSMITH");
        assert_eq!(claims["iss"], auth.issuer());
        assert_eq!(claims["iat"], 1_700_000_000u64);
        assert_eq!(claims["exp"], 1_700_000_000u64 + 59 * 60);
        let sig = Signature::try_from(URL_SAFE_NO_PAD.decode(parts[2]).unwrap().as_slice()).unwrap();
        let vk = VerifyingKey::<Sha256>::new(public);
        vk.verify(format!("{}.{}", parts[0], parts[1]).as_bytes(), &sig).unwrap();
        // Tampering breaks it.
        assert!(vk.verify(format!("{}.{}x", parts[0], parts[1]).as_bytes(), &sig).is_err());
        // The cached token is reused.
        let a = auth.token();
        assert_eq!(a, auth.token());
    }

    #[test]
    fn fingerprint_matches_spki_digest() {
        let k = key();
        let der = k.to_public_key().to_public_key_der().unwrap();
        let expect = format!("SHA256:{}", STANDARD.encode(Sha256::digest(der.as_bytes())));
        assert_eq!(public_key_fingerprint(&k).unwrap(), expect);
        // 32-byte digest → 44 base64 characters.
        assert_eq!(expect.len(), "SHA256:".len() + 44);
    }

    #[test]
    fn loads_plain_and_encrypted_keys() {
        let k = key();
        let plain = k.to_pkcs8_pem(LineEnding::LF).unwrap();
        assert_eq!(load_private_key(plain.as_bytes(), None).unwrap(), k);

        // OpenSSL's default for `openssl pkcs8 -topk8 -v2 aes256`: PBKDF2-HMAC-SHA256 + AES-256-CBC.
        let salt = [7u8; 16];
        let iv = [9u8; 16];
        let params = pkcs8::pkcs5::pbes2::Parameters::pbkdf2_sha256_aes256cbc(2048, &salt, &iv).unwrap();
        let der = k.to_pkcs8_der().unwrap();
        let info = pkcs8::PrivateKeyInfo::try_from(der.as_bytes()).unwrap();
        let enc = info.encrypt_with_params(params, "s3cret").unwrap();
        let pem = enc.to_pem("ENCRYPTED PRIVATE KEY", LineEnding::LF).unwrap();
        assert_eq!(load_private_key(pem.as_bytes(), Some("s3cret")).unwrap(), k);
        assert!(load_private_key(pem.as_bytes(), Some("wrong")).is_err());
        assert!(load_private_key(pem.as_bytes(), None).is_err());

        // The crate's own default (scrypt + AES-256-CBC).
        let pem = k.to_pkcs8_encrypted_pem(&mut rand::thread_rng(), "pw", LineEnding::LF).unwrap();
        assert_eq!(load_private_key(pem.as_bytes(), Some("pw")).unwrap(), k);

        // PKCS#1.
        use rsa::pkcs1::EncodeRsaPrivateKey;
        let pem = k.to_pkcs1_pem(LineEnding::LF).unwrap();
        assert_eq!(load_private_key(pem.as_bytes(), None).unwrap(), k);
        assert!(load_private_key(b"garbage", None).is_err());
    }

    #[test]
    fn auth_headers() {
        let a = Auth::Bearer { token: "tok".into(), kind: "PROGRAMMATIC_ACCESS_TOKEN" };
        assert_eq!(a.header(), ("Bearer tok".to_string(), "PROGRAMMATIC_ACCESS_TOKEN"));
    }
}
