//! CA certificates the user or their administrator added to macOS as trusted.
//!
//! Apple's built-in roots (the system domain) aren't copied: the guest has its own list.

use anyhow::{Context, Result};
use core_foundation::array::{CFArray, CFArrayRef};
use core_foundation::base::{CFType, TCFType};
use core_foundation::dictionary::CFDictionary;
use core_foundation::number::CFNumber;
use core_foundation::string::CFString;
use security_framework::base::Error;
use security_framework::certificate::SecCertificate;
use security_framework::trust_settings::{Domain, TrustSettings};
use security_framework_sys::base::errSecSuccess;
use security_framework_sys::trust_settings::SecTrustSettingsCopyTrustSettings;
use std::collections::BTreeMap;
use std::path::Path;

type Settings = CFArray<CFDictionary<CFString, CFType>>;

/// The certificate's trust settings in `domain`.
fn settings(cert: &SecCertificate, domain: Domain) -> Result<Settings> {
    let mut array: CFArrayRef = std::ptr::null();
    unsafe {
        let status = SecTrustSettingsCopyTrustSettings(cert.as_concrete_TypeRef(), domain.into(), &mut array);
        if status != errSecSuccess {
            return Err(Error::from_code(status).into());
        }
        Ok(CFArray::wrap_under_create_rule(array))
    }
}

/// Whether these settings trust (or deny) a certificate for any TLS server; None if they
/// don't say. The keys are described in Apple's SecTrustSettings.h.
fn tls_trust(settings: &Settings) -> Option<bool> {
    if settings.is_empty() {
        return Some(true); // "always trust"
    }
    for s in settings.iter() {
        let get = |key: &'static str| s.find(CFString::from_static_string(key)).map(|v| v.clone());
        // Limited to one host name or one app, e.g. a browser's exception for a site.
        // The guest can't apply such a limit, and must not trust more than the Mac does.
        if get("kSecTrustSettingsPolicyString").is_some() || get("kSecTrustSettingsApplication").is_some() {
            continue;
        }
        let policy = get("kSecTrustSettingsPolicyName").and_then(|v| v.downcast::<CFString>());
        if policy.is_some_and(|p| p != "sslServer") {
            continue;
        }
        let result = get("kSecTrustSettingsResult").and_then(|v| v.downcast::<CFNumber>()).and_then(|n| n.to_i64());
        match result {
            None | Some(1 | 2) => return Some(true), // TrustRoot (the default), TrustAsRoot
            Some(3) => return Some(false),           // Deny
            _ => {}                                  // Unspecified
        }
    }
    None
}

/// The certificates (DER) macOS trusts for TLS servers in these domains, sorted.
/// Earlier domains override later ones; macOS's order is user, admin, system.
pub fn trusted(domains: &[Domain]) -> Result<Vec<Vec<u8>>> {
    let mut certs = BTreeMap::new();
    for &domain in domains {
        for cert in TrustSettings::new(domain).iter().with_context(|| format!("listing {domain:?} trust settings"))? {
            if let Some(trust) = tls_trust(&settings(&cert, domain)?) {
                certs.entry(cert.to_der()).or_insert(trust);
            }
        }
    }
    Ok(certs.into_iter().filter(|(_, trust)| *trust).map(|(der, _)| der).collect())
}

fn pem(der: &[u8]) -> String {
    let b64 = crate::guest::base64(der);
    let mut s = String::from("-----BEGIN CERTIFICATE-----\n");
    for line in b64.as_bytes().chunks(64) {
        s += std::str::from_utf8(line).unwrap(); // base64 is ASCII
        s.push('\n');
    }
    s + "-----END CERTIFICATE-----\n"
}

/// Write the user's and administrator's trusted CAs for the guest under `etc`.
/// Returns how many there are.
pub fn write(etc: &Path) -> Result<usize> {
    let certs = trusted(&[Domain::User, Domain::Admin])?;
    if !certs.is_empty() {
        let dir = etc.join("pki/ca-trust/source/anchors");
        std::fs::create_dir_all(&dir)?;
        let p = dir.join("lwm-mac.crt");
        let bundle: String = certs.iter().map(|c| pem(c)).collect();
        std::fs::write(&p, bundle).with_context(|| format!("writing {}", p.display()))?;
    }
    Ok(certs.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pem_format() {
        assert_eq!(pem(b"foo"), "-----BEGIN CERTIFICATE-----\nZm9v\n-----END CERTIFICATE-----\n");
        // 48 bytes fill one 64-column line; the 49th starts another
        let lines = |n| pem(&vec![0; n]).lines().map(str::len).collect::<Vec<_>>();
        assert_eq!(lines(48), [27, 64, 25]);
        assert_eq!(lines(49), [27, 64, 4, 25]);
    }

    #[test]
    fn trust_rules() {
        let dict = |policy: Option<&str>, result: Option<i64>, limit: Option<&'static str>| {
            let mut v = Vec::new();
            let key = CFString::from_static_string;
            v.extend(policy.map(|p| (key("kSecTrustSettingsPolicyName"), CFString::new(p).as_CFType())));
            v.extend(result.map(|r| (key("kSecTrustSettingsResult"), CFNumber::from(r).as_CFType())));
            v.extend(limit.map(|l| (key(l), CFString::new("example.com").as_CFType())));
            CFDictionary::from_CFType_pairs(&v)
        };
        let ssl = Some("sslServer");
        let trust = |d: &[CFDictionary<CFString, CFType>]| tls_trust(&CFArray::from_CFTypes(d));
        assert_eq!(trust(&[]), Some(true));
        assert_eq!(trust(&[dict(ssl, Some(1), None)]), Some(true));
        assert_eq!(trust(&[dict(ssl, Some(2), None)]), Some(true));
        assert_eq!(trust(&[dict(None, None, None)]), Some(true));
        assert_eq!(trust(&[dict(ssl, Some(3), None)]), Some(false));
        assert_eq!(trust(&[dict(ssl, Some(4), None)]), None);
        assert_eq!(trust(&[dict(Some("SMIME"), Some(1), None)]), None);
        assert_eq!(trust(&[dict(Some("SMIME"), Some(1), None), dict(ssl, Some(1), None)]), Some(true));
        assert_eq!(trust(&[dict(ssl, Some(1), Some("kSecTrustSettingsPolicyString"))]), None);
        assert_eq!(trust(&[dict(ssl, Some(1), Some("kSecTrustSettingsApplication"))]), None);
    }

    // The system domain is the only one that's never empty.
    #[test]
    fn system_roots() {
        let certs = trusted(&[Domain::System]).unwrap();
        assert!(certs.len() > 50, "{}", certs.len());
        assert!(certs.windows(2).all(|w| w[0] < w[1]), "sorted, no duplicates");
        for c in &certs {
            SecCertificate::from_der(c).unwrap();
        }
    }

    // What's in the user and admin domains depends on the Mac, so only check that the
    // file matches the count.
    #[test]
    fn writes_a_file_only_when_there_are_certs() {
        let etc = std::env::temp_dir().join(format!("lwm-keychain-test-{}", std::process::id()));
        let n = write(&etc).unwrap();
        let bundle = std::fs::read_to_string(etc.join("pki/ca-trust/source/anchors/lwm-mac.crt"));
        let _ = std::fs::remove_dir_all(&etc);
        assert_eq!(bundle.map_or(0, |b| b.matches("-----BEGIN CERTIFICATE-----").count()), n);
    }
}
