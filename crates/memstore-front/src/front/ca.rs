//! The built-in local CA, for the home network: created once (`ca init`), its key kept in the data directory
//! (0600) and nowhere else (the login keychain is left alone). It issues the front's leaf for `<name>.local`,
//! `localhost` and this machine's addresses; `ca export` writes the root for phones and laptops to trust.

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use rcgen::{
    BasicConstraints, CertificateParams, CidrSubnet, DistinguishedName, DnType,
    ExtendedKeyUsagePurpose, GeneralSubtree, IsCa, Issuer, KeyPair, KeyUsagePurpose,
    NameConstraints, SanType,
};

use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;

use super::listen::{self, Certs};
use crate::files;

const ROOT_PEM: &str = "root.pem";
const ROOT_KEY: &str = "root.key";
const LEAF_PEM: &str = "leaf.pem";
const LEAF_KEY: &str = "leaf.key";
/// The root's lifetime: ten years.
const ROOT_DAYS: u64 = 3650;
/// The leaf's: under Apple's 825-day cap for certificates from a root a person installed (and the 398 days of
/// publicly trusted ones), renewed a month before it ends.
const LEAF_DAYS: u64 = 397;
const LEAF_RENEW_BEFORE: Duration = Duration::from_secs(30 * 86_400);

/// The names the CA may vouch for (its name constraints, RFC 5280 4.2.1.10): `*.local` and `localhost`.
const PERMITTED_NAMES: &[&str] = &["local", "localhost"];
/// The IPv4 networks it may vouch for: loopback, the private ranges, and shared address space (100.64.0.0/10, where
/// Tailscale and carrier NAT hand out addresses).
const PERMITTED_V4: &[([u8; 4], u8)] = &[
    ([127, 0, 0, 0], 8),
    ([10, 0, 0, 0], 8),
    ([172, 16, 0, 0], 12),
    ([192, 168, 0, 0], 16),
    ([100, 64, 0, 0], 10),
];

/// What the root's name constraints permit: a key stolen from this machine signs nothing a device that trusts the
/// root would take for a website on the internet. (IP subtrees as well as DNS ones: without them, an IP address in
/// a leaf would be unconstrained.)
fn name_constraints() -> NameConstraints {
    let mut permitted: Vec<GeneralSubtree> = PERMITTED_NAMES
        .iter()
        .map(|n| GeneralSubtree::DnsName(n.to_string()))
        .collect();
    for (net, bits) in PERMITTED_V4 {
        let mask = (u32::MAX << (32 - u32::from(*bits))).to_be_bytes();
        permitted.push(GeneralSubtree::IpAddress(CidrSubnet::V4(*net, mask)));
    }
    // ::1/128 and unique local addresses (fc00::/7).
    let mut one = [0u8; 16];
    one[15] = 1;
    permitted.push(GeneralSubtree::IpAddress(CidrSubnet::V6(one, [0xff; 16])));
    let mut ula = [0u8; 16];
    ula[0] = 0xfc;
    let mut ula_mask = [0u8; 16];
    ula_mask[0] = 0xfe;
    permitted.push(GeneralSubtree::IpAddress(CidrSubnet::V6(ula, ula_mask)));
    NameConstraints {
        permitted_subtrees: permitted,
        excluded_subtrees: Vec::new(),
    }
}

/// Whether the root's name constraints let it vouch for `ip`.
fn permitted_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(a) => {
            let a = u32::from(a);
            PERMITTED_V4.iter().any(|(net, bits)| {
                let mask = u32::MAX << (32 - u32::from(*bits));
                a & mask == u32::from_be_bytes(*net)
            })
        }
        IpAddr::V6(a) => a.is_loopback() || (a.segments()[0] & 0xfe00) == 0xfc00,
    }
}

/// Whether the root at `pem` carries name constraints (one made before they were added doesn't).
fn constrained(pem: &str) -> bool {
    x509_parser::pem::parse_x509_pem(pem.as_bytes())
        .ok()
        .and_then(|(_, p)| {
            p.parse_x509()
                .ok()
                .map(|c| matches!(c.name_constraints(), Ok(Some(_))))
        })
        .unwrap_or(false)
}

fn ca_dir(dir: &Path) -> PathBuf {
    dir.join(super::FRONT_DIR).join("ca")
}

pub fn root_path(dir: &Path) -> PathBuf {
    ca_dir(dir).join(ROOT_PEM)
}

pub fn exists(dir: &Path) -> bool {
    ca_dir(dir).join(ROOT_PEM).is_file() && ca_dir(dir).join(ROOT_KEY).is_file()
}

/// This machine's local host name (what `<name>.local` answers to on the network), lower-case.
pub fn local_name() -> String {
    let from = |cmd: &str, args: &[&str]| {
        std::process::Command::new(cmd)
            .args(args)
            .stderr(std::process::Stdio::null())
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|s| !s.is_empty())
    };
    let raw = if cfg!(target_os = "macos") {
        from("/usr/sbin/scutil", &["--get", "LocalHostName"])
    } else {
        None
    }
    .or_else(|| from("hostname", &[]))
    .unwrap_or_else(|| "ampup-memory".into());
    let first = raw.split('.').next().unwrap_or(&raw);
    clean_name(first).unwrap_or_else(|_| "ampup-memory".into())
}

/// A host label: letters, digits and dashes, lower-case, without `.local`.
pub fn clean_name(n: &str) -> Result<String> {
    let n = n.trim().trim_end_matches('.').to_ascii_lowercase();
    let n = n.strip_suffix(".local").unwrap_or(&n).to_string();
    if n.is_empty()
        || n.len() > 63
        || n.starts_with('-')
        || n.ends_with('-')
        || !n.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    {
        bail!("{n:?} isn't a host name: letters, digits and dashes (it is served as <name>.local)");
    }
    Ok(n)
}

/// This machine's IPv4 addresses but loopback and link-local, in the networks the CA may vouch for: what other devices
/// on the network reach it at. (A public address is left out: the CA can't vouch for it; `front --acme` can.)
pub fn lan_ips() -> Vec<IpAddr> {
    let mut v: Vec<IpAddr> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .map(|i| i.ip())
        .filter(|ip| match ip {
            IpAddr::V4(a) => {
                !a.is_loopback() && !a.is_link_local() && !a.is_unspecified() && permitted_ip(*ip)
            }
            IpAddr::V6(_) => false,
        })
        .collect();
    v.sort();
    v.dedup();
    v
}

fn duration_days(d: u64) -> Duration {
    Duration::from_secs(d * 86_400)
}

/// `ca init`: makes the root (ECDSA P-256, ten years), its key 0600 in `<dir>/front/ca/`.
pub fn init(dir_arg: Option<&Path>, name: Option<&str>) -> Result<()> {
    let (dir, _) = files::setup(dir_arg)?;
    let mut c = super::load(&dir)?;
    if let Some(n) = name {
        c.name = Some(clean_name(n)?);
        super::save(&dir, &c)?;
    }
    let name = c.name.clone().unwrap_or_else(local_name);
    if exists(&dir) {
        let pem = std::fs::read_to_string(root_path(&dir))?;
        let info = listen::cert_info(&pem)?;
        println!(
            "The local CA exists already: {} (until {}). Nothing was changed.",
            root_path(&dir).display(),
            humantime::format_rfc3339_seconds(info.not_after)
        );
        if !constrained(&pem) {
            println!(
                "It has no name constraints, so its key could sign for any website on the devices that trust it. \
                 Make a constrained one: move {} aside, run `ampup-memory ca init` again, and install the \
                 new root on your devices (removing the old one).",
                ca_dir(&dir).display()
            );
        }
        println!("Export it for your devices: `ampup-memory ca export`");
        return Ok(());
    }
    let d = super::private_dir(&dir, "ca")?;
    let key = KeyPair::generate().context("generate the CA key")?;
    let mut p = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    dn.push(
        DnType::CommonName,
        format!("AmpUp Memory personal CA ({name})"),
    );
    dn.push(DnType::OrganizationName, "AmpUp Memory personal server");
    p.distinguished_name = dn;
    p.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    p.name_constraints = Some(name_constraints());
    p.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::CrlSign,
        KeyUsagePurpose::DigitalSignature,
    ];
    let now = SystemTime::now();
    p.not_before = (now - Duration::from_secs(3600)).into();
    p.not_after = (now + duration_days(ROOT_DAYS)).into();
    // No serial given: rcgen derives one from the fresh key, unique per certificate.
    let cert = p.self_signed(&key).context("sign the CA")?;
    files::write_private(&d.join(ROOT_KEY), key.serialize_pem().as_bytes())?;
    std::fs::write(d.join(ROOT_PEM), cert.pem())?;
    files::set_mode(&d.join(ROOT_PEM), 0o644)?;
    println!("Created the local CA \"AmpUp Memory personal CA ({name})\", valid ten years:");
    println!("  root          {}", d.join(ROOT_PEM).display());
    println!(
        "  key           {} (readable by you alone; it stays on this machine, out of your keychain)",
        d.join(ROOT_KEY).display()
    );
    println!("  fingerprint   SHA-256 {}", fingerprint(cert.der()));
    println!("\nNext: `ampup-memory ca export` for your devices, then `ampup-memory front`.");
    Ok(())
}

fn fingerprint(der: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(der)
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

/// The names the leaf is for: `<name>.local`, `localhost`, loopback, and the LAN addresses.
pub fn leaf_names(name: &str) -> Vec<String> {
    let mut v = vec![
        format!("{name}.local"),
        "localhost".to_string(),
        "127.0.0.1".to_string(),
        "::1".to_string(),
    ];
    v.extend(lan_ips().into_iter().map(|ip| ip.to_string()));
    v
}

/// Serves a leaf for `name` and this machine's addresses: the saved one where it still covers them and has more
/// than a month to run, else a new one from the CA (saved, then swapped in).
pub fn keep_leaf(dir: &Path, name: &str, certs: &Arc<Certs>) -> Result<()> {
    let d = super::private_dir(dir, "local")?;
    let want = leaf_names(name);
    let (pem_p, key_p) = (d.join(LEAF_PEM), d.join(LEAF_KEY));
    if let (Ok(pem), Ok(key)) = (
        std::fs::read_to_string(&pem_p),
        std::fs::read_to_string(&key_p),
    ) && let Ok(info) = listen::cert_info(&pem)
    {
        let covers = want
            .iter()
            .all(|w| info.names.iter().any(|n| n.eq_ignore_ascii_case(w)));
        let fresh = info
            .not_after
            .duration_since(SystemTime::now())
            .is_ok_and(|left| left > LEAF_RENEW_BEFORE);
        if covers && fresh {
            if !certs.has_current() {
                certs.set(listen::certified_key(&pem, &key)?);
                eprintln!("local CA: serving the leaf for {}", info.names.join(", "));
            }
            return Ok(());
        }
    }
    let (pem, key) = issue_leaf(dir, &want)?;
    files::write_private(&key_p, key.as_bytes())?;
    std::fs::write(&pem_p, &pem)?;
    certs.set(listen::certified_key(&pem, &key)?);
    eprintln!("local CA: issued a new leaf for {}", want.join(", "));
    Ok(())
}

/// A leaf (ECDSA P-256, serverAuth) for `names`, signed by the CA, chained with the root: (chain PEM, key PEM).
fn issue_leaf(dir: &Path, names: &[String]) -> Result<(String, String)> {
    let cd = ca_dir(dir);
    let root_pem = std::fs::read_to_string(cd.join(ROOT_PEM)).with_context(|| {
        format!(
            "{} (run `ampup-memory ca init`)",
            cd.join(ROOT_PEM).display()
        )
    })?;
    let root_key =
        KeyPair::from_pem(&std::fs::read_to_string(cd.join(ROOT_KEY))?).context("the CA key")?;
    let issuer = Issuer::from_ca_cert_pem(&root_pem, root_key).context("the CA certificate")?;
    let mut p = CertificateParams::default();
    p.subject_alt_names = names
        .iter()
        .map(|n| match n.parse::<IpAddr>() {
            Ok(ip) => Ok(SanType::IpAddress(ip)),
            Err(_) => Ok(SanType::DnsName(
                n.clone().try_into().map_err(|e| anyhow!("{n}: {e}"))?,
            )),
        })
        .collect::<Result<_>>()?;
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, names[0].clone());
    p.distinguished_name = dn;
    p.is_ca = IsCa::ExplicitNoCa;
    p.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    p.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    p.use_authority_key_identifier_extension = true;
    let now = SystemTime::now();
    p.not_before = (now - Duration::from_secs(3600)).into();
    p.not_after = (now + duration_days(LEAF_DAYS)).into();
    // No serial given: rcgen derives one from the fresh key, unique per certificate.
    let key = KeyPair::generate().context("generate the leaf key")?;
    let cert = p.signed_by(&key, &issuer).context("sign the leaf")?;
    Ok((format!("{}{}", cert.pem(), root_pem), key.serialize_pem()))
}

/// `ca export`: writes the root (PEM) for other devices, and says how each kind installs it.
pub fn export(dir_arg: Option<&Path>, to: Option<&Path>) -> Result<()> {
    let (dir, _) = files::setup(dir_arg)?;
    if !exists(&dir) {
        bail!(
            "no local CA in {}: run `ampup-memory ca init`",
            dir.display()
        );
    }
    let pem = std::fs::read_to_string(root_path(&dir))?;
    let to = to
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("ampup-memory-ca.crt"));
    std::fs::write(&to, &pem).with_context(|| format!("write {}", to.display()))?;
    let der = CertificateDer::pem_slice_iter(pem.as_bytes())
        .next()
        .ok_or_else(|| anyhow!("no certificate in {}", root_path(&dir).display()))?
        .map_err(|e| anyhow!("{}: {e}", root_path(&dir).display()))?;
    let c = super::load(&dir)?;
    let name = c.name.clone().unwrap_or_else(local_name);
    println!(
        "Wrote the local CA's root to {} (the certificate only; its key stays here).",
        to.display()
    );
    println!("Fingerprint: SHA-256 {}", fingerprint(&der));
    println!("Check it matches on each device before trusting it. Then:\n");
    println!("iPhone / iPad");
    println!("  1. AirDrop or email the file to the device and open it: \"Profile Downloaded\".");
    println!("  2. Settings > General > VPN & Device Management > the profile > Install.");
    println!(
        "  3. Settings > General > About > Certificate Trust Settings: turn on full trust for"
    );
    println!(
        "     \"AmpUp Memory personal CA ({name})\". Without this step it isn't trusted for websites.\n"
    );
    println!("Another Mac");
    println!("  1. Open the file: Keychain Access adds it.");
    println!(
        "  2. Double-click \"AmpUp Memory personal CA ({name})\" > Trust > When using this certificate:"
    );
    println!("     Always Trust, and close the window (it asks for your password).\n");
    println!("Android");
    println!(
        "  Settings > Security & privacy > More security settings > Encryption & credentials >"
    );
    println!(
        "  Install a certificate > CA certificate, and pick the file. (Chrome trusts it; an app trusts"
    );
    println!("  it only if it opts in to user CAs.)\n");
    println!(
        "Devices then reach the memory at https://{name}.local{} (or this Mac's address on the network).",
        match c.listen().rsplit_once(':').map(|(_, p)| p) {
            Some("443") | None => String::new(),
            Some(p) => format!(":{p}"),
        }
    );
    Ok(())
}
