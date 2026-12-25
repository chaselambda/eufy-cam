//! eufy-cam: package detection from a Eufy camera.
//!
//!   eufy-cam capture [--loop 60s]   capture + classify (once, or every interval)
//!   eufy-cam server                 MQTT broker (:MQTT_PORT) + healthcheck (:3000)
//!   eufy-cam auth [CODE | --tfa CODE]  interactive Eufy login (captcha / 2FA)
//!   eufy-cam detect IMAGE           classify one image and write its annotated copy
//!   eufy-cam eval                   score detection on package-detection-eval/
//!   eufy-cam simulate-package [true|false]
//!   eufy-cam simulate-led-button
//!
//! Run from the repo directory: state lives in ./data and frames in ./captured.

mod broker;
mod capture;
mod detector;
mod eval;
mod eufy;
mod image_proc;
#[macro_use]
mod log;
mod mqtt;
mod prefilter;
mod server;
mod simulate;
mod slack;
mod util;

use anyhow::{bail, Result};

const USAGE: &str = "usage: eufy-cam <capture [--loop 60s] | server | auth [CODE | --tfa CODE] | detect IMAGE | eval | simulate-package [true|false] | simulate-led-button>";

fn main() {
    let _ = dotenvy::dotenv();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    if let Err(e) = rt.block_on(dispatch(args)) {
        error!(format!("{e:#}"));
        std::process::exit(1);
    }
}

async fn dispatch(args: Vec<String>) -> Result<()> {
    let cmd = args.first().map(String::as_str).unwrap_or("");
    let rest = &args[args.len().min(1)..];
    match cmd {
        "capture" => {
            let interval = match rest.iter().position(|a| a == "--loop") {
                Some(i) => match rest.get(i + 1).and_then(|s| util::parse_duration(s)) {
                    Some(d) => Some(d),
                    None => bail!("Invalid --loop duration. Use format: 60s, 5m, 1h"),
                },
                None => None,
            };
            capture::run(interval).await
        }
        "server" => server::run().await,
        "auth" => auth(rest).await,
        "detect" => detect(rest).await,
        "eval" => eval::run().await,
        "simulate-package" => {
            let exists = rest.first().map_or(true, |a| !a.eq_ignore_ascii_case("false"));
            println!("Simulating package detection: exists={exists}");
            mqtt::publish_package_status(exists).await
        }
        "simulate-led-button" => simulate::led_button().await,
        _ => bail!(USAGE),
    }
}

/// Classify one saved frame, like a capture cycle minus the camera, the
/// pre-filter and MQTT. The annotated copy lands in a sibling
/// snapshots_annotated/ folder.
async fn detect(args: &[String]) -> Result<()> {
    let [path] = args else { bail!("usage: eufy-cam detect IMAGE") };
    let path = std::path::Path::new(path);
    let img = image_proc::load(path)?;
    let r = detector::Detector::new().detect(&img, &path.display().to_string()).await?;
    println!("{}", serde_json::to_string_pretty(&r)?);
    let verdict = image_proc::Verdict {
        package_detected: r.package_detected,
        confidence: &r.confidence,
        description: &r.description,
    };
    println!("annotated: {}", image_proc::add_text_overlay(&img, path, &verdict)?.display());
    Ok(())
}

/// Port of scripts/auth.js: run once to fetch a captcha (saved to
/// data/captcha.png), again with the solved code, or with --tfa CODE.
async fn auth(args: &[String]) -> Result<()> {
    let user = std::env::var("EUFY_USERNAME").unwrap_or_default();
    let pass = std::env::var("EUFY_PASSWORD").unwrap_or_default();
    if user.is_empty() || pass.is_empty() {
        bail!("EUFY_USERNAME and EUFY_PASSWORD must be set");
    }
    let mut opts = eufy::LoginOptions { verify_code: None, captcha: None, force: false };
    match args {
        [flag, code] if flag == "--tfa" => {
            println!("Submitting 2FA code...");
            opts.verify_code = Some(code.clone());
        }
        [code] => {
            let id = std::fs::read_to_string("./data/captcha-id.txt")
                .map_err(|_| anyhow::anyhow!("No ./data/captcha-id.txt found - run without args first to fetch the captcha."))?;
            let id = id.trim().to_string();
            println!("Submitting captcha code for id={id}...");
            opts.captcha = Some((id, code.clone()));
        }
        [] => println!("Connecting (will fetch captcha if challenged)..."),
        _ => bail!("usage: eufy-cam auth [CODE | --tfa CODE]"),
    }
    let e = eufy::Eufy::new(std::path::Path::new("./data"), &user, &pass).await?;
    let r = e.api.lock().await.login(opts).await;
    match r {
        Ok(()) => println!("\n✓ Authenticated. Token saved to data/persistent.json"),
        Err(eufy::AuthError::Captcha { id, image_data_url }) => {
            capture::save_captcha(&id, &image_data_url);
            println!("\nCAPTCHA required (id={id})");
            println!("  image: {}", std::fs::canonicalize("./data/captcha.png").unwrap_or_default().display());
            println!("  solve it, then run: eufy-cam auth <CODE>\n");
        }
        Err(eufy::AuthError::TwoFactor) => {
            println!("\n2FA required. Get the code from email/app, then run:");
            println!("  eufy-cam auth --tfa <CODE>\n");
        }
        Err(e) => bail!("{e}"),
    }
    Ok(())
}
