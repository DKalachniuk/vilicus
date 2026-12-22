use anyhow::{Context, Result};
use axum_server::tls_rustls::RustlsConfig;
use qrcode::{QrCode, render::svg};
use rcgen::generate_simple_self_signed;
use rustls::pki_types::{CertificateDer, pem::PemObject};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{ErrorKind, Write},
    net::SocketAddr,
    path::Path,
};

/// Keep the same certificate across restarts. The key stays in the gateway user's profile.
pub async fn tls(dir: &Path, listen: SocketAddr) -> Result<(RustlsConfig, String)> {
    let path = dir.join(format!(
        "identity-{}.pem",
        listen.ip().to_string().replace(':', "_")
    ));
    let pem = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let identity = generate_simple_self_signed(vec![listen.ip().to_string()])?;
            let pem = format!(
                "{}{}",
                identity.cert.pem(),
                identity.signing_key.serialize_pem()
            )
            .into_bytes();
            let mut file = tempfile::NamedTempFile::new_in(dir)?;
            file.write_all(&pem)?;
            file.as_file().sync_all()?;
            match file.persist_noclobber(&path) {
                Ok(_) => pem,
                Err(e) if e.error.kind() == ErrorKind::AlreadyExists => fs::read(&path)?,
                Err(e) => return Err(e).context("Saving the gateway identity"),
            }
        }
        Err(e) => return Err(e.into()),
    };
    let cert = CertificateDer::from_pem_slice(&pem).context("Reading gateway certificate")?;
    let fingerprint = Sha256::digest(cert.as_ref())
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":");
    Ok((RustlsConfig::from_pem(pem.clone(), pem).await?, fingerprint))
}

// The card lives outside the installation directory and already contains the credential.
// Keep this marker stable so a gateway update can change the card layout independently.
const CODE_MARKER: &str = "<span id=\"pairing-code\"><code>";

pub fn card_code(html: &str) -> Option<&str> {
    let (_, after) = html
        .split_once(CODE_MARKER)
        .or_else(|| html.split_once("and enter <code>"))?;
    let (code, _) = after.split_once("</code>")?;
    (code.len() == 32 && code.bytes().all(|b| b.is_ascii_hexdigit())).then_some(code)
}

pub fn load_or_create_card(
    path: &Path,
    origins: &crate::origin::Origins,
    fingerprint: &str,
) -> Result<String> {
    let origin = origins.preferred();
    let direct = &origins.direct;
    let notice = if origins.named.is_some() {
        "<p>The named address requires a trusted certificate for that hostname. If a proxy handles HTTPS, its certificate differs from the direct gateway certificate.</p>"
    } else {
        ""
    };
    let previous = match fs::read_to_string(path) {
        Ok(card) => Some(card),
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(e) => return Err(e).context("Reading the pairing card"),
    };
    let code = match previous.as_deref() {
        Some(html) => card_code(html)
            .with_context(|| {
                format!(
                    "Invalid pairing card at {}. Restore it or move it aside to pair again.",
                    path.display()
                )
            })?
            .to_owned(),
        None => vilicus_client::Uuid::new_v4().simple().to_string(),
    };
    let qr = QrCode::new(format!("{origin}/#pair={code}"))?
        .render::<svg::Color>()
        .min_dimensions(256, 256)
        .build();
    // The card is a local file and must render before the gateway is trusted.
    let icon = base64::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        vilicus_helper::icon::SVG,
    );
    let html = format!(
        r#"<!doctype html><meta charset="utf-8"><title>Pair with Vilicus</title>
<link rel="icon" href="data:image/svg+xml;base64,{icon}">
<style>body{{font:18px system-ui;max-width:38em;margin:8vh auto;padding:1em}}svg{{display:block}}code{{overflow-wrap:anywhere}}</style>
<h1><img alt="" width="36" height="36" style="vertical-align:middle" src="data:image/svg+xml;base64,{icon}"> Pair with Vilicus</h1><p>Connect your phone to the VPN, then scan this code with its camera.</p>
{qr}<p>Or open <a href="{origin}">{origin}</a> and enter {CODE_MARKER}{code}</code></span>.</p>
<p>You can also enter this code at another enabled gateway in the same Vilicus network after the gateways sync.</p>
{notice}<p>For direct access at <a href="{direct}">{direct}</a>, verify the gateway certificate on first use. Its SHA-256 fingerprint is <code>{fingerprint}</code>.</p>
<p>Updates and restarts keep this code. To revoke it, stop the gateway, delete this card, and restart.</p>"#
    );
    if previous.as_deref() != Some(&html) {
        let mut file =
            tempfile::NamedTempFile::new_in(path.parent().context("Missing card directory")?)?;
        file.write_all(html.as_bytes())?;
        file.as_file().sync_all()?;
        file.persist(path).context("Saving the pairing card")?;
    }
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_phone_pairing_survives_upgrade_and_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pair.html");
        let origin = crate::origin::Origins {
            direct: "https://127.0.0.1:7780".into(),
            named: None,
        };
        let original = "925abcc3a4b34f538146960204e5249f";
        fs::write(&path, format!("and enter <code>{original}</code>")).unwrap();
        let start = || load_or_create_card(&path, &origin, "fingerprint").unwrap();
        let named = crate::origin::Origins {
            direct: origin.direct.clone(),
            named: Some("https://desk.example".into()),
        };
        assert_eq!(
            load_or_create_card(&path, &named, "fingerprint").unwrap(),
            original
        );
        let html = fs::read_to_string(&path).unwrap();
        assert!(html.contains("https://desk.example"));
        assert!(html.contains(&origin.direct));
        assert_eq!(start(), original);
        let card = fs::read_to_string(&path).unwrap();
        assert!(card.contains(r#"rel="icon" href="data:image/svg+xml;base64,"#));
        assert_eq!(start(), original);
        fs::remove_file(&path).unwrap();
        let fresh = start();
        assert_ne!(fresh, original);
        assert_eq!(start(), fresh);
        fs::write(&path, "incomplete card").unwrap();
        assert!(load_or_create_card(&path, &origin, "fingerprint").is_err());
        assert_eq!(fs::read_to_string(path).unwrap(), "incomplete card");
    }
}
