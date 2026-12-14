//! Minimal Let's Encrypt (ACME, RFC 8555) client. Ownership of the name is proven with a DNS record
//! created through the Cloudflare API, so the PC never has to be reachable from the public internet.

use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use ring::digest::{digest, SHA256};
use ring::rand::SystemRandom;
use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;

const PRODUCTION: &str = "https://acme-v02.api.letsencrypt.org/directory";
const STAGING: &str = "https://acme-staging-v02.api.letsencrypt.org/directory";

pub fn cert_path(dir: &Path) -> PathBuf {
    dir.join("le-cert.pem")
}
pub fn key_path(dir: &Path) -> PathBuf {
    dir.join("le-key.pem")
}
pub fn token_path(dir: &Path) -> PathBuf {
    dir.join("cloudflare-token.txt")
}

fn b64(b: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(b)
}

fn http() -> reqwest::Client {
    reqwest::Client::builder().user_agent("pfo-host/1.0").timeout(Duration::from_secs(30)).build().unwrap()
}

type Res<T> = Result<T, String>;
fn e<E: std::fmt::Display>(x: E) -> String {
    x.to_string()
}

pub async fn terms_url(staging: bool) -> Res<String> {
    let dir: Value = http().get(if staging { STAGING } else { PRODUCTION }).send().await.map_err(e)?.json().await.map_err(e)?;
    Ok(dir["meta"]["termsOfService"].as_str().unwrap_or("").to_string())
}

struct Acme {
    http: reqwest::Client,
    key: EcdsaKeyPair,
    rng: SystemRandom,
    directory: Value,
    kid: Option<String>,
    nonce: Option<String>,
}

struct Reply {
    json: Value,
    text: String,
    location: Option<String>,
}

impl Acme {
    fn jwk(&self) -> String {
        let p = self.key.public_key().as_ref(); // 0x04 || X || Y
        format!("{{\"crv\":\"P-256\",\"kty\":\"EC\",\"x\":\"{}\",\"y\":\"{}\"}}", b64(&p[1..33]), b64(&p[33..65]))
    }

    /// Signed POST. A `None` payload is a "POST-as-GET" (read).
    async fn post(&mut self, url: &str, payload: Option<String>) -> Res<Reply> {
        for attempt in 0.. {
            if self.nonce.is_none() {
                let r = self.http.head(self.directory["newNonce"].as_str().unwrap_or("")).send().await.map_err(e)?;
                self.nonce = r.headers().get("replay-nonce").and_then(|v| v.to_str().ok()).map(String::from);
            }
            let nonce = self.nonce.take().ok_or("Let's Encrypt gave no nonce")?;
            let id = match &self.kid {
                Some(kid) => format!("\"kid\":\"{kid}\""),
                None => format!("\"jwk\":{}", self.jwk()),
            };
            let protected = b64(format!("{{\"alg\":\"ES256\",{id},\"nonce\":\"{nonce}\",\"url\":\"{url}\"}}").as_bytes());
            let body = payload.as_ref().map(|p| b64(p.as_bytes())).unwrap_or_default();
            let sig = self.key.sign(&self.rng, format!("{protected}.{body}").as_bytes()).map_err(|_| "signing failed")?;
            let jws = json!({"protected": protected, "payload": body, "signature": b64(sig.as_ref())}).to_string();

            let r = self.http.post(url).header("content-type", "application/jose+json").body(jws).send().await.map_err(e)?;
            self.nonce = r.headers().get("replay-nonce").and_then(|v| v.to_str().ok()).map(String::from);
            let status = r.status();
            let location = r.headers().get("location").and_then(|v| v.to_str().ok()).map(String::from);
            let text = r.text().await.map_err(e)?;
            if !status.is_success() {
                if attempt < 2 && text.contains("badNonce") {
                    continue;
                }
                return Err(format!("Let's Encrypt refused ({}): {text}", status.as_u16()));
            }
            return Ok(Reply { json: serde_json::from_str(&text).unwrap_or(Value::Null), text, location });
        }
        unreachable!()
    }
}

/// Obtains a certificate for `domain` and writes it to the data folder.
pub async fn issue(domain: &str, data: &Path, staging: bool, log: &(dyn Fn(&str) + Sync)) -> Res<()> {
    let token = std::fs::read_to_string(token_path(data)).map_err(|_| "No Cloudflare token saved. Run get-cert.cmd first.")?;
    let cf = Cloudflare { http: http(), token: token.trim().to_string() };

    let rng = SystemRandom::new();
    let account_file = data.join(if staging { "acme-account-staging.pk8" } else { "acme-account.pk8" });
    let pkcs8 = match std::fs::read_to_string(&account_file).ok().and_then(|s| STANDARD.decode(s.trim()).ok()) {
        Some(k) => k,
        None => {
            let k = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).map_err(|_| "key generation failed")?.as_ref().to_vec();
            std::fs::write(&account_file, STANDARD.encode(&k)).map_err(e)?;
            k
        }
    };
    let key = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &pkcs8, &rng).map_err(|_| "bad account key")?;

    // DNS: the name must point at this PC's Tailscale address.
    let zone = cf.find_zone(domain).await?;
    match tailscale_ip() {
        Some(ip) => {
            log(&format!("DNS: {domain} -> {ip}"));
            cf.upsert(&zone, "A", domain, &ip).await?;
        }
        None => log("Warning: no Tailscale address found on this PC, leaving the DNS address record alone."),
    }

    let client = http();
    let directory: Value = client.get(if staging { STAGING } else { PRODUCTION }).send().await.map_err(e)?.json().await.map_err(e)?;
    let mut acme = Acme { http: client, key, rng, directory, kid: None, nonce: None };

    log("Registering with Let's Encrypt...");
    let url = acme.directory["newAccount"].as_str().unwrap_or("").to_string();
    let account = acme.post(&url, Some("{\"termsOfServiceAgreed\":true}".into())).await?;
    acme.kid = Some(account.location.ok_or("no account URL")?);

    let url = acme.directory["newOrder"].as_str().unwrap_or("").to_string();
    let order = acme.post(&url, Some(json!({"identifiers": [{"type": "dns", "value": domain}]}).to_string())).await?;
    let order_url = order.location.clone().ok_or("no order URL")?;
    let finalize_url = order.json["finalize"].as_str().ok_or("no finalize URL")?.to_string();
    let challenge_name = format!("_acme-challenge.{domain}");

    let verify = async {
        for authz_url in order.json["authorizations"].as_array().cloned().unwrap_or_default() {
            let authz_url = authz_url.as_str().unwrap_or("").to_string();
            let authz = acme.post(&authz_url, None).await?;
            if authz.json["status"] == "valid" {
                continue;
            }
            let challenge = authz.json["challenges"].as_array().and_then(|c| c.iter().find(|c| c["type"] == "dns-01")).cloned().ok_or("no DNS challenge offered")?;
            let thumbprint = b64(digest(&SHA256, acme.jwk().as_bytes()).as_ref());
            let key_auth = format!("{}.{thumbprint}", challenge["token"].as_str().unwrap_or(""));
            let txt = b64(digest(&SHA256, key_auth.as_bytes()).as_ref());

            log("Creating the DNS proof record...");
            cf.delete_all(&zone, "TXT", &challenge_name).await?;
            cf.create(&zone, "TXT", &challenge_name, &txt, 60).await?;
            wait_for_txt(&challenge_name, &txt, log).await;

            acme.post(challenge["url"].as_str().unwrap_or(""), Some("{}".into())).await?;
            let mut tries = 0;
            loop {
                tokio::time::sleep(Duration::from_millis(2500)).await;
                let check = acme.post(&authz_url, None).await?;
                match check.json["status"].as_str() {
                    Some("valid") => break,
                    Some("invalid") => return Err(format!("Let's Encrypt could not verify the DNS record: {}", check.text)),
                    _ if tries > 40 => return Err("Let's Encrypt took too long to verify the DNS record".into()),
                    _ => tries += 1,
                }
            }
            log("Ownership verified.");
        }
        Ok::<(), String>(())
    }
    .await;
    let _ = cf.delete_all(&zone, "TXT", &challenge_name).await; // a leftover proof record is harmless
    verify?;

    let cert_key = rcgen::KeyPair::generate().map_err(e)?;
    // The request must name only the real domain (the library's default adds a placeholder name, which Let's Encrypt rejects).
    let mut params = rcgen::CertificateParams::new(vec![domain.to_string()]).map_err(e)?;
    params.distinguished_name = rcgen::DistinguishedName::new();
    params.distinguished_name.push(rcgen::DnType::CommonName, domain);
    let csr = params.serialize_request(&cert_key).map_err(e)?;
    let mut state = acme.post(&finalize_url, Some(json!({"csr": b64(csr.der())}).to_string())).await?.json;
    let mut tries = 0;
    while state["status"] != "valid" {
        if state["status"] == "invalid" || tries > 40 {
            return Err(format!("Let's Encrypt did not issue the certificate: {state}"));
        }
        tries += 1;
        tokio::time::sleep(Duration::from_millis(2500)).await;
        state = acme.post(&order_url, None).await?.json;
    }
    let pem = acme.post(state["certificate"].as_str().ok_or("no certificate URL")?, None).await?.text;

    std::fs::write(key_path(data), cert_key.serialize_pem()).map_err(e)?;
    std::fs::write(cert_path(data), pem).map_err(e)?;
    log(if staging { "Certificate saved (STAGING: a test certificate, browsers will not trust it)." } else { "Certificate saved." });
    Ok(())
}

async fn wait_for_txt(name: &str, value: &str, log: &(dyn Fn(&str) + Sync)) {
    log("Waiting for the DNS record to become visible...");
    let client = http();
    for _ in 0..30 {
        tokio::time::sleep(Duration::from_secs(4)).await;
        let r = client.get(format!("https://cloudflare-dns.com/dns-query?name={name}&type=TXT")).header("accept", "application/dns-json").send().await;
        if let Ok(r) = r {
            if r.text().await.is_ok_and(|t| t.contains(value)) {
                tokio::time::sleep(Duration::from_secs(5)).await;
                return;
            }
        }
    }
}

/// This PC's Tailscale address (the 100.64.0.0/10 range), if any.
pub fn tailscale_ip() -> Option<String> {
    // Asking the OS which local address would be used to reach a Tailscale address needs no extra API.
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("100.100.100.100:53").ok()?;
    match socket.local_addr().ok()?.ip() {
        std::net::IpAddr::V4(ip) if ip.octets()[0] == 100 && ip.octets()[1] & 0xC0 == 64 => Some(ip.to_string()),
        _ => None,
    }
}

/// The few Cloudflare DNS calls we need. The token only needs "Edit zone DNS" on the one zone.
struct Cloudflare {
    http: reqwest::Client,
    token: String,
}

impl Cloudflare {
    async fn call(&self, method: reqwest::Method, path: &str, body: Option<Value>) -> Res<Value> {
        let mut req = self.http.request(method, format!("https://api.cloudflare.com/client/v4/{path}")).bearer_auth(&self.token);
        if let Some(b) = body {
            req = req.header("content-type", "application/json").body(b.to_string());
        }
        let r = req.send().await.map_err(e)?;
        let status = r.status().as_u16();
        let v: Value = serde_json::from_str(&r.text().await.map_err(e)?).map_err(|_| "Cloudflare sent an unreadable reply")?;
        if v["success"] != true {
            return Err(if status == 401 || status == 403 {
                "Cloudflare rejected the token. It needs the \"Edit zone DNS\" permission for this domain.".into()
            } else {
                format!("Cloudflare error: {}", v["errors"])
            });
        }
        Ok(v["result"].clone())
    }

    /// Finds the zone that owns the name (tries play.example.com, then example.com, ...).
    async fn find_zone(&self, name: &str) -> Res<String> {
        let parts: Vec<&str> = name.split('.').collect();
        for i in 0..parts.len().saturating_sub(1) {
            let r = self.call(reqwest::Method::GET, &format!("zones?name={}", parts[i..].join(".")), None).await?;
            if let Some(id) = r.get(0).and_then(|z| z["id"].as_str()) {
                return Ok(id.to_string());
            }
        }
        Err(format!("The Cloudflare token cannot see a zone for {name}."))
    }

    async fn create(&self, zone: &str, kind: &str, name: &str, content: &str, ttl: u32) -> Res<()> {
        let body = json!({"type": kind, "name": name, "content": content, "ttl": ttl, "proxied": false});
        self.call(reqwest::Method::POST, &format!("zones/{zone}/dns_records"), Some(body)).await.map(|_| ())
    }

    async fn delete_all(&self, zone: &str, kind: &str, name: &str) -> Res<()> {
        let list = self.call(reqwest::Method::GET, &format!("zones/{zone}/dns_records?type={kind}&name={name}"), None).await?;
        for r in list.as_array().cloned().unwrap_or_default() {
            if let Some(id) = r["id"].as_str() {
                self.call(reqwest::Method::DELETE, &format!("zones/{zone}/dns_records/{id}"), None).await?;
            }
        }
        Ok(())
    }

    async fn upsert(&self, zone: &str, kind: &str, name: &str, content: &str) -> Res<()> {
        let list = self.call(reqwest::Method::GET, &format!("zones/{zone}/dns_records?type={kind}&name={name}"), None).await?;
        match list.get(0) {
            None => self.create(zone, kind, name, content, 300).await,
            Some(first) if first["content"] == content && first["proxied"] == false => Ok(()),
            Some(first) => {
                let body = json!({"type": kind, "name": name, "content": content, "ttl": 300, "proxied": false});
                self.call(reqwest::Method::PUT, &format!("zones/{zone}/dns_records/{}", first["id"].as_str().unwrap_or("")), Some(body)).await.map(|_| ())
            }
        }
    }
}
