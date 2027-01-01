//! HaioPass Server — GUI-less Linux server build with HaioGate login.
//!
//! Reuses the same in-process HaioGate tunnel, HTTP proxy, SOCKS5 (TCP+UDP)
//! and domain routing modules as the desktop app, without Tauri/WebView/GTK
//! or an OS keyring.

#![allow(dead_code)]
#![allow(unused_imports)]
#![allow(clippy::needless_borrow)]

pub mod config;
pub mod connlog;
pub mod device;
pub mod domains;
pub mod error;
pub mod gate;
pub mod portal;
pub mod proxy;
pub mod traffic;

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::RwLock;
use tracing::{info, warn};

const HELP: &str = "\
HaioPass Server 0.1.0 — GUI-less HaioGate proxy for Linux servers

USAGE:
  haipass-server [COMMAND] [OPTIONS]

COMMANDS:
  login          Log in with mobile + OTP, pick an account and save its tunnel
  logout         Remove the saved login session and device key
  run            Run the proxy in the foreground (default when no command)
  start          Start as a background daemon and write a PID file
  stop           Stop the daemon named by the PID file
  status         Show daemon state, login/session and a config summary
  set-key <URL>  Save a haio:// access key manually, then exit
  bypass         Manage domains that always go DIRECT:
                 bypass list | set <a,b> | add <a,b> | remove <a,b>
  show-config    Print the effective configuration
  help           Show this help

LOGIN OPTIONS:
  --mobile <09...>       Mobile number (prompted if omitted)
  --otp <code>           OTP code (prompted if omitted)
  --account <ID>         Account id to apply (choose interactively otherwise)
  --device-name <NAME>   Device name sent during primary device enrollment
  --portal-url <URL>     Override portal base URL (default https://portal.haio.ir/api/v1/)

OPTIONS:
  -c, --config <DIR>      Config directory (default ~/.haipass-server)
      --access-url <URL>  Access key (haio://...); also HAIO_ACCESS_URL
      --http-port <PORT>  HTTP proxy port (default 11032)
      --socks-port <PORT> SOCKS5 TCP+UDP port (default 11031)
      --bind <ADDR>       Listen address (default 127.0.0.1; use 0.0.0.0 for LAN)
      --bypass <A,B>      Extra domains that always go DIRECT (comma-separated)
      --bypass-file <P>   File with one DIRECT domain per line
      --pid-file <PATH>   PID file (default <config>/haipass-server.pid)
      --log-level <LVL>   trace|debug|info|warn|error (default info)
      --no-fetch          Skip the remote domain fetch, use cache/fallback
  -h, --help              Show this help

ENVIRONMENT:
  HAIPASS_CONFIG_DIR, HAIO_ACCESS_URL, HAIO_HTTP_PORT, HAIO_SOCKS_PORT,
  HAIO_BIND, HAIO_BYPASS, HAIO_BYPASS_FILE, HAIO_PID_FILE, HAIO_LOG_LEVEL,
  HAIO_NO_FETCH=1, HAIO_PORTAL_BASE_URL, RUST_LOG

EXAMPLES:
  haipass-server login
  haipass-server bypass add google.com,github.com
  haipass-server run
  HAIPASS_CONFIG_DIR=/var/lib/haipass-server haipass-server run --bind 0.0.0.0
  curl -x http://127.0.0.1:11032 https://example.com

Install as a systemd service (starts automatically on reboot) with deploy/install.sh.
";

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct CliError(String);

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for CliError {}

impl From<String> for CliError {
    fn from(s: String) -> Self {
        Self(s)
    }
}
impl From<&str> for CliError {
    fn from(s: &str) -> Self {
        Self(s.to_string())
    }
}
impl From<std::io::Error> for CliError {
    fn from(e: std::io::Error) -> Self {
        Self(e.to_string())
    }
}
impl From<crate::error::HaioError> for CliError {
    fn from(e: crate::error::HaioError) -> Self {
        Self(e.to_string())
    }
}
impl From<device::DeviceError> for CliError {
    fn from(e: device::DeviceError) -> Self {
        Self(e.to_string())
    }
}
impl From<portal::error::PortalError> for CliError {
    fn from(e: portal::error::PortalError) -> Self {
        Self(e.to_string())
    }
}

type Result<T> = std::result::Result<T, CliError>;

// ---------------------------------------------------------------------------
// Options / CLI
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Options {
    config_dir: PathBuf,
    access_url: Option<String>,
    http_port: u16,
    socks_port: u16,
    bind: String,
    bypass: Vec<String>,
    bypass_file: Option<PathBuf>,
    pid_file: PathBuf,
    log_level: String,
    no_fetch: bool,
    mobile: Option<String>,
    otp: Option<String>,
    account: Option<String>,
    device_name: Option<String>,
    portal_url: Option<String>,
}

fn env_or(default: &str, key: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_string())
}

fn env_port(key: &str, default: u16) -> u16 {
    std::env::var(key)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

impl Options {
    fn from_env() -> Self {
        let config_dir = PathBuf::from(env_or(
            config::Store::config_dir().to_string_lossy().as_ref(),
            "HAIPASS_CONFIG_DIR",
        ));
        let pid_file = PathBuf::from(env_or(
            config_dir
                .join("haipass-server.pid")
                .to_string_lossy()
                .as_ref(),
            "HAIO_PID_FILE",
        ));
        let bypass = std::env::var("HAIO_BYPASS")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        Self {
            config_dir,
            access_url: std::env::var("HAIO_ACCESS_URL").ok(),
            http_port: env_port("HAIO_HTTP_PORT", 11032),
            socks_port: env_port("HAIO_SOCKS_PORT", 11031),
            bind: env_or("127.0.0.1", "HAIO_BIND"),
            bypass,
            bypass_file: std::env::var("HAIO_BYPASS_FILE").ok().map(PathBuf::from),
            pid_file,
            log_level: env_or("info", "RUST_LOG"),
            no_fetch: std::env::var("HAIO_NO_FETCH")
                .map(|v| v == "1")
                .unwrap_or(false),
            mobile: std::env::var("HAIO_MOBILE").ok(),
            otp: std::env::var("HAIO_OTP").ok(),
            account: std::env::var("HAIO_ACCOUNT").ok(),
            device_name: std::env::var("HAIO_DEVICE_NAME").ok(),
            portal_url: std::env::var("HAIO_PORTAL_BASE_URL").ok(),
        }
    }
}

fn next_value(args: &[String], i: &mut usize, flag: &str) -> Result<String> {
    *i += 1;
    if *i >= args.len() {
        return Err(CliError(format!("{} requires a value", flag)));
    }
    Ok(args[*i].clone())
}

/// Parse argv. Flags may appear before or after the command. Leftover
/// positional tokens are available to commands such as `set-key`.
fn parse_args() -> Result<(String, Vec<String>, Options)> {
    let mut opts = Options::from_env();
    // HAIO_LOG_LEVEL takes precedence over RUST_LOG for our own log level.
    if let Ok(level) = std::env::var("HAIO_LOG_LEVEL") {
        opts.log_level = level;
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut positional = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "-h" | "--help" | "help" => return Ok(("help".into(), positional, opts)),
            "-c" | "--config" => {
                let v = next_value(&args, &mut i, a)?;
                opts.config_dir = PathBuf::from(v.clone());
                if std::env::var("HAIO_PID_FILE").is_err() {
                    opts.pid_file = opts.config_dir.join("haipass-server.pid");
                }
            }
            "--access-url" => opts.access_url = Some(next_value(&args, &mut i, a)?),
            "--http-port" => {
                let v = next_value(&args, &mut i, a)?;
                opts.http_port = v
                    .parse()
                    .map_err(|_| CliError(format!("invalid port: {}", v)))?;
            }
            "--socks-port" => {
                let v = next_value(&args, &mut i, a)?;
                opts.socks_port = v
                    .parse()
                    .map_err(|_| CliError(format!("invalid port: {}", v)))?;
            }
            "--bind" => opts.bind = next_value(&args, &mut i, a)?,
            "--bypass" => {
                let v = next_value(&args, &mut i, a)?;
                opts.bypass.extend(
                    v.split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty()),
                );
            }
            "--bypass-file" => {
                opts.bypass_file = Some(PathBuf::from(next_value(&args, &mut i, a)?));
            }
            "--pid-file" => opts.pid_file = PathBuf::from(next_value(&args, &mut i, a)?),
            "--log-level" => opts.log_level = next_value(&args, &mut i, a)?,
            "--mobile" => opts.mobile = Some(next_value(&args, &mut i, a)?),
            "--otp" => opts.otp = Some(next_value(&args, &mut i, a)?),
            "--account" => opts.account = Some(next_value(&args, &mut i, a)?),
            "--device-name" => opts.device_name = Some(next_value(&args, &mut i, a)?),
            "--portal-url" => opts.portal_url = Some(next_value(&args, &mut i, a)?),
            "--no-fetch" => opts.no_fetch = true,
            _ if a.starts_with('-') => return Err(CliError(format!("unknown option: {}", a))),
            _ => positional.push(a.to_string()),
        }
        i += 1;
    }

    let command = if positional.is_empty() {
        "run".to_string()
    } else {
        positional.remove(0)
    };
    Ok((command, positional, opts))
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn mask_url(url: &str) -> String {
    if let Some(idx) = url.find("://") {
        let prefix_end = idx + 3;
        if let Some(at) = url[prefix_end..].find('@') {
            return format!("{}***{}", &url[..prefix_end], &url[prefix_end + at..]);
        }
    }
    url.to_string()
}

fn summary(store: &config::Store, opts: &Options) -> String {
    let s = store.get();
    let server = s
        .gate_config
        .as_ref()
        .map(|g| format!("{}:{} (sni {})", g.server, g.port, g.sni))
        .unwrap_or_else(|| "<no access key>".into());
    let source = match s.config_source {
        config::ConfigSource::Haiogate => "haiogate",
        config::ConfigSource::Manual => "manual",
    };
    let session = if opts.config_dir.join("portal-session.json").exists() {
        "saved login session"
    } else {
        "no saved session"
    };
    let device = s
        .device_certificate
        .as_ref()
        .map(|cert| format!("{} ({})", cert.identity_id, cert.fingerprint_prefix()))
        .unwrap_or_else(|| "none".into());
    format!(
        "access key : {}\n\
         key source : {}\n\
         login      : {}\n\
         device     : {}\n\
         http proxy : {}:{} (HTTP)\n\
         socks5     : {}:{} (TCP+UDP)\n\
         domains    : {} cached, {} bypass, {} presets\n\
         config dir : {}\n\
         pid file   : {}",
        server,
        source,
        session,
        device,
        opts.bind,
        s.http_proxy_port,
        opts.bind,
        s.proxy_port,
        s.cached_domains.len(),
        s.bypass_domains.len(),
        s.enabled_presets.len(),
        opts.config_dir.display(),
        opts.pid_file.display(),
    )
}

fn pid_from_file(path: &Path) -> Result<Option<i32>> {
    match fs::read_to_string(path) {
        Ok(s) => Ok(s.trim().parse::<i32>().ok()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn process_alive(pid: i32) -> bool {
    // kill(pid, 0) only checks permissions/existence, it sends no signal.
    unsafe { libc::kill(pid, 0) == 0 }
}

fn init_tracing(level: &str) {
    let filter = tracing_subscriber::EnvFilter::try_new(level)
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .try_init();
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

fn load_store(opts: &Options) -> Result<config::Store> {
    fs::create_dir_all(&opts.config_dir)?;
    // Config::Store::config_dir() reads HAIPASS_CONFIG_DIR; make the CLI
    // --config value authoritative over any inherited env var.
    std::env::set_var("HAIPASS_CONFIG_DIR", &opts.config_dir);
    Ok(config::Store::load().unwrap_or_else(|e| {
        warn!("Could not load state ({}) — starting with defaults", e);
        config::Store::new()
    }))
}

fn device_key_path(config_dir: &Path, identity_id: &str) -> PathBuf {
    config_dir.join(format!("device-{}.key", identity_id))
}

fn write_secret_file(path: &Path, content: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, content)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

fn prompt_line(label: &str) -> Result<String> {
    eprint!("{}", label);
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    let value = line.trim().to_string();
    if value.is_empty() {
        return Err(CliError("no value entered".into()));
    }
    Ok(value)
}

fn parse_domain_list(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .filter_map(|s| {
            let normalized = domains::normalize::normalize_domain(s);
            if normalized.is_none() {
                warn!("Ignoring invalid bypass domain: {}", s);
            }
            normalized
        })
        .collect()
}

fn read_bypass_file(path: &Path) -> Result<Vec<String>> {
    let file = File::open(path)
        .map_err(|e| CliError(format!("open bypass file {}: {}", path.display(), e)))?;
    let mut out = Vec::new();
    for line in std::io::BufReader::new(file).lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(domain) = domains::normalize::normalize_domain(trimmed) {
            out.push(domain);
        } else {
            warn!(
                "Ignoring invalid bypass domain in {}: {}",
                path.display(),
                trimmed
            );
        }
    }
    Ok(out)
}

fn merge_domains(target: &mut Vec<String>, incoming: &[String]) {
    for d in incoming {
        if !target
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(d))
        {
            target.push(d.clone());
        }
    }
}

/// Read an access key from stdin with terminal echo disabled, so the password
/// never lands in shell history or on screen. Falls back to a plain read when
/// stdin is not a TTY (piped input from a provisioning script).
fn prompt_access_url() -> Result<String> {
    use std::io::BufRead;
    eprint!("Access key (haio://password@server:port?sni=...): ");
    let _ = std::io::stderr().flush();

    #[cfg(unix)]
    let mut termios = {
        unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            if libc::isatty(libc::STDIN_FILENO) == 1
                && libc::tcgetattr(libc::STDIN_FILENO, &mut t) == 0
            {
                let mut no_echo = t;
                no_echo.c_lflag &= !libc::ECHO;
                let _ = libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &no_echo);
                Some(t)
            } else {
                None
            }
        }
    };

    let mut line = String::new();
    let read = std::io::stdin().lock().read_line(&mut line);

    #[cfg(unix)]
    if let Some(t) = termios.take() {
        unsafe {
            let _ = libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &t);
        }
    }

    read.map_err(|e| CliError(format!("read access key: {}", e)))?;
    eprintln!();
    let url = line.trim().to_string();
    if url.is_empty() {
        return Err("No access key entered".into());
    }
    Ok(url)
}

fn print_accounts(accounts: &[portal::models::AccountView]) {
    for (i, account) in accounts.iter().enumerate() {
        println!(
            "  {}. {} | {} | status={} | category={} | device_lock={}",
            i + 1,
            account.id,
            if account.package_name.is_empty() {
                &account.package
            } else {
                &account.package_name
            },
            account.status,
            account.category,
            account.device_lock,
        );
    }
}

async fn cmd_login(opts: &Options) -> Result<()> {
    if let Some(url) = &opts.portal_url {
        std::env::set_var("HAIO_PORTAL_BASE_URL", url);
    }
    let mut store = load_store(opts)?;
    let portal = portal::PortalService::new();

    let mobile = match &opts.mobile {
        Some(v) => v.clone(),
        None => prompt_line("Mobile number (09...): ")?,
    };
    let otp_request = portal.request_otp(&mobile).await?;
    if let Some(retry) = otp_request.retry_after {
        println!("OTP already sent; retry after {} seconds.", retry);
    } else if let Some(expires) = otp_request.expires_in {
        println!("OTP sent (valid for {} seconds).", expires);
    } else {
        println!("OTP sent.");
    }
    let otp = match &opts.otp {
        Some(v) => v.clone(),
        None => prompt_line("OTP code: ")?,
    };
    let user = portal.login_otp(&mobile, &otp).await?;
    println!(
        "Logged in as {} ({})",
        if user.display_name.is_empty() {
            &user.username
        } else {
            &user.display_name
        },
        user.mobile.clone().unwrap_or_default()
    );

    let accounts = portal.list_accounts().await?;
    if accounts.is_empty() {
        return Err("No HaioGate accounts found for this user.".into());
    }
    let selected = if let Some(id) = &opts.account {
        accounts
            .iter()
            .find(|a| a.id == *id)
            .ok_or_else(|| CliError(format!("Account '{}' was not found.", id)))?
            .clone()
    } else if accounts.len() == 1 {
        accounts[0].clone()
    } else {
        println!("Accounts:");
        print_accounts(&accounts);
        let choice = prompt_line("Select an account number: ")?;
        let index = choice
            .trim()
            .parse::<usize>()
            .map_err(|_| CliError("Invalid account selection.".into()))?;
        accounts
            .get(index.saturating_sub(1))
            .ok_or_else(|| CliError("Invalid account selection.".into()))?
            .clone()
    };

    let detail = portal.account_detail(&selected.id).await?;
    if detail.base.device_lock {
        let device_name = opts
            .device_name
            .clone()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(device::identity::default_device_name);
        let identity_id = device::identity::identity_id_for(&selected.id, None);
        if let Some(old) = store.get().device_certificate.clone() {
            if old.identity_id != identity_id {
                let _ = fs::remove_file(device_key_path(&opts.config_dir, &old.identity_id));
            }
        }
        let key_path = device_key_path(&opts.config_dir, &identity_id);
        let csr_pem = if key_path.exists() {
            let key_pem = fs::read_to_string(&key_path)?;
            device::csr::csr_from_key_pem(&key_pem)?
        } else {
            let generated = device::csr::generate_identity()?;
            write_secret_file(&key_path, &generated.key_pem)?;
            generated.csr_pem
        };
        let request_id =
            uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, identity_id.as_bytes()).to_string();
        let result = portal
            .primary_enroll(&selected.id, &csr_pem, &device_name, &request_id)
            .await?;
        let credential = result
            .credential
            .clone()
            .ok_or("Portal did not return a device credential.")?;
        if result.certificate.trim().is_empty()
            || result.device_fingerprint.trim().is_empty()
            || credential.server.trim().is_empty()
            || credential.password.is_empty()
            || credential.port == 0
        {
            return Err("Portal returned an incomplete device enrollment.".into());
        }
        let sni = if credential.sni.trim().is_empty() {
            credential.server.clone()
        } else {
            credential.sni.clone()
        };
        let meta = device::DeviceCertificate {
            identity_id: identity_id.clone(),
            account_id: Some(result.account_id.clone()),
            member_id: result.member_id.clone(),
            certificate_pem: result.certificate.clone(),
            ca_chain_pem: result.ca_chain.clone(),
            fingerprint: result.device_fingerprint.clone(),
            cert_expires_at: result.cert_expires_at.clone(),
            device_name: device_name.clone(),
            platform: device::identity::platform_name().to_string(),
            enrolled_at: chrono::Utc::now().timestamp(),
        };
        let gate = config::GateConfig {
            password: credential.password.clone(),
            server: credential.server.clone(),
            port: credential.port as u16,
            sni,
            device_identity_id: Some(identity_id.clone()),
        };
        let state = store.get_mut();
        state.access_url = String::new();
        state.gate_config = Some(gate);
        state.device_certificate = Some(meta);
        state.config_source = config::ConfigSource::Haiogate;
        state.haiogate_account_id = Some(selected.id.clone());
        store.save()?;
        println!(
            "Device enrolled and tunnel config saved for account {} (identity {}).",
            selected.id, identity_id
        );
    } else {
        if detail.access_url.trim().is_empty() {
            return Err("This account has no usable access link.".into());
        }
        let gate = config::access_url::parse_access_url(&detail.access_url)
            .ok_or("Portal returned an invalid access link.")?;
        if let Some(old) = store.get().device_certificate.clone() {
            let _ = fs::remove_file(device_key_path(&opts.config_dir, &old.identity_id));
        }
        let state = store.get_mut();
        state.access_url = detail.access_url.clone();
        state.gate_config = Some(gate);
        state.device_certificate = None;
        state.config_source = config::ConfigSource::Haiogate;
        state.haiogate_account_id = Some(selected.id.clone());
        store.save()?;
        println!("Tunnel config saved for account {}.", selected.id);
    }

    println!("{}", summary(&store, opts));
    Ok(())
}

async fn cmd_logout(opts: &Options) -> Result<()> {
    let mut store = load_store(opts)?;
    let portal = portal::PortalService::new();
    portal.logout().await;
    if let Some(meta) = store.get().device_certificate.clone() {
        let _ = fs::remove_file(device_key_path(&opts.config_dir, &meta.identity_id));
    }
    let state = store.get_mut();
    let was_haiogate = matches!(state.config_source, config::ConfigSource::Haiogate);
    if was_haiogate {
        state.gate_config = None;
        state.access_url.clear();
        state.haiogate_account_id = None;
        state.config_source = config::ConfigSource::Manual;
    }
    state.device_certificate = None;
    store.save()?;
    println!("Logged out; portal session and saved device key removed.");
    Ok(())
}

fn cmd_bypass(opts: &Options, positional: &[String]) -> Result<()> {
    let mut store = load_store(opts)?;
    let action = positional.first().map(String::as_str).unwrap_or("list");
    match action {
        "list" => {
            for domain in &store.get().bypass_domains {
                println!("{}", domain);
            }
            if store.get().bypass_domains.is_empty() {
                println!("(no direct bypass domains)");
            }
        }
        "set" | "add" | "remove" => {
            let raw = positional.get(1).map(String::as_str).unwrap_or("");
            let domains = parse_domain_list(raw);
            if domains.is_empty() {
                return Err(CliError(format!(
                    "Usage: haipass-server bypass {} <domain1,domain2>",
                    action
                )));
            }
            let state = store.get_mut();
            match action {
                "set" => state.bypass_domains = domains,
                "add" => merge_domains(&mut state.bypass_domains, &domains),
                "remove" => {
                    state.bypass_domains.retain(|existing| {
                        !domains.iter().any(|d| existing.eq_ignore_ascii_case(d))
                    });
                }
                _ => unreachable!(),
            }
            store.save()?;
            println!(
                "Saved {} direct bypass domain(s).",
                store.get().bypass_domains.len()
            );
            for d in &store.get().bypass_domains {
                println!("  {}", d);
            }
        }
        other => {
            return Err(CliError(format!(
                "unknown bypass action '{}'\n\nUsage: haipass-server bypass list|set|add|remove <domains>",
                other
            )));
        }
    }
    Ok(())
}

async fn cmd_set_key(opts: &Options, positional: &[String]) -> Result<()> {
    let url = match opts
        .access_url
        .clone()
        .or_else(|| positional.first().cloned())
    {
        Some(url) => url,
        None => prompt_access_url()?,
    };
    let gate = config::access_url::parse_access_url(&url)
        .ok_or("Invalid access key — expected haio://password@server:port?sni=...")?;
    let mut store = load_store(opts)?;
    if let Some(old) = store.get().device_certificate.clone() {
        let _ = fs::remove_file(device_key_path(&opts.config_dir, &old.identity_id));
    }
    let state = store.get_mut();
    state.gate_config = Some(gate);
    state.config_source = config::ConfigSource::Manual;
    state.haiogate_account_id = None;
    state.device_certificate = None;
    store.save()?;
    println!("Saved access key: {}", mask_url(&url));
    println!("{}", summary(&store, opts));
    Ok(())
}

fn cmd_show_config(opts: &Options) -> Result<()> {
    let store = load_store(opts)?;
    println!("{}", summary(&store, opts));
    Ok(())
}

fn cmd_status(opts: &Options) -> Result<()> {
    match pid_from_file(&opts.pid_file)? {
        Some(pid) if process_alive(pid) => println!("running (pid {})", pid),
        _ => println!("stopped"),
    }
    let store = load_store(opts)?;
    println!("{}", summary(&store, opts));
    Ok(())
}

async fn cmd_stop(opts: &Options) -> Result<()> {
    let pid = pid_from_file(&opts.pid_file)?
        .ok_or("No PID file — daemon does not appear to be running")?;
    if !process_alive(pid) {
        let _ = fs::remove_file(&opts.pid_file);
        return Err(CliError(format!("Daemon pid {} is not running", pid)));
    }
    unsafe { libc::kill(pid, libc::SIGTERM) };
    // Give it a moment to shut down cleanly (stop listeners, drop PID file).
    for _ in 0..50 {
        if !process_alive(pid) {
            println!("stopped (pid {})", pid);
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    unsafe { libc::kill(pid, libc::SIGKILL) };
    let _ = fs::remove_file(&opts.pid_file);
    println!("force-stopped (pid {})", pid);
    Ok(())
}

/// Spawn `run` with all settings passed through the environment, so the
/// access-key password never appears in `ps` output.
async fn cmd_start(opts: &Options) -> Result<()> {
    if let Some(pid) = pid_from_file(&opts.pid_file)? {
        if process_alive(pid) {
            return Err(CliError(format!("Daemon already running (pid {})", pid)));
        }
    }
    fs::create_dir_all(&opts.config_dir)?;
    let log_path = opts.config_dir.join("haipass-server.log");
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)?;
    let log_err = log.try_clone()?;

    let mut cmd = std::process::Command::new(std::env::current_exe()?);
    cmd.arg("run")
        .env("HAIPASS_CONFIG_DIR", &opts.config_dir)
        .env("HAIO_PID_FILE", &opts.pid_file)
        .env("HAIO_HTTP_PORT", opts.http_port.to_string())
        .env("HAIO_SOCKS_PORT", opts.socks_port.to_string())
        .env("HAIO_BIND", &opts.bind)
        .env("HAIO_LOG_LEVEL", &opts.log_level)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err));
    if let Some(url) = &opts.access_url {
        cmd.env("HAIO_ACCESS_URL", url);
    }
    if !opts.bypass.is_empty() {
        cmd.env("HAIO_BYPASS", opts.bypass.join(","));
    }
    if let Some(path) = &opts.bypass_file {
        cmd.env("HAIO_BYPASS_FILE", path);
    }
    if opts.no_fetch {
        cmd.env("HAIO_NO_FETCH", "1");
    }
    // Put the daemon in its own process group so a terminal hangup does not
    // take it down with the shell that started it.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let child = cmd.spawn()?;
    fs::write(&opts.pid_file, child.id().to_string())?;
    println!("started (pid {}) — log: {}", child.id(), log_path.display());
    Ok(())
}

/// Resolve the domain set: persisted cache first, then a live fetch, then the
/// built-in fallback list. Any bypass domains (config + CLI) are layered on by
/// the router itself, which always checks them first.
async fn resolve_domains(store: &mut config::Store, opts: &Options) -> Vec<String> {
    let cached = store.get().cached_domains.clone();
    if !cached.is_empty() {
        info!("Using {} cached domains", cached.len());
        return cached;
    }
    if !opts.no_fetch {
        match domains::fetcher::fetch_domains().await {
            Ok(list) if !list.is_empty() => {
                info!("Fetched {} domains", list.len());
                store.get_mut().cached_domains = list.clone();
                store.get_mut().last_fetch = Some(chrono::Utc::now().timestamp());
                let _ = store.save();
                return list;
            }
            Ok(_) => warn!("Domain fetch returned an empty list"),
            Err(e) => warn!("Domain fetch failed ({}), using fallback", e),
        }
    }
    let fallback = domains::fallback::FALLBACK_DOMAINS
        .iter()
        .map(|s| s.to_string())
        .collect::<Vec<_>>();
    info!("Using {} built-in fallback domains", fallback.len());
    fallback
}

async fn cmd_run(opts: &Options) -> Result<()> {
    init_tracing(&opts.log_level);
    info!("HaioPass Server starting");

    let mut store = load_store(opts)?;
    if let Some(url) = &opts.access_url {
        let gate = config::access_url::parse_access_url(url)
            .ok_or("Invalid access key — expected haio://password@server:port?sni=...")?;
        store.get_mut().gate_config = Some(gate);
    }
    // CLI/config ports and bypass list are the authoritative runtime values.
    store.get_mut().http_proxy_port = opts.http_port;
    store.get_mut().proxy_port = opts.socks_port;
    let cli_bypass = parse_domain_list(&opts.bypass.join(","));
    merge_domains(&mut store.get_mut().bypass_domains, &cli_bypass);
    if let Some(path) = &opts.bypass_file {
        let file_bypass = read_bypass_file(path)?;
        merge_domains(&mut store.get_mut().bypass_domains, &file_bypass);
    }
    store.get_mut().enabled = true;
    store.save()?;

    let mut gate = store
        .get()
        .gate_config
        .clone()
        .ok_or("No access key saved. Run `login` or `set-key <URL>` first.")?;

    // Device-locked accounts keep the certificate metadata in state.json and
    // the matching private key in a 0600 file inside the config directory.
    // Load it into the in-memory TLS registry on every start (reboot-safe).
    if let Some(cert) = store.get().device_certificate.clone() {
        let key_path = device_key_path(&opts.config_dir, &cert.identity_id);
        let key_pem = fs::read_to_string(&key_path).map_err(|e| {
            CliError(format!(
                "read device key {}: {} (run `login` again)",
                key_path.display(),
                e
            ))
        })?;
        device::identity::register_material(&cert, &key_pem)?;
        if gate.device_identity_id.is_none() {
            gate.device_identity_id = Some(cert.identity_id.clone());
        }
        info!(
            "loaded device identity '{}' from {}",
            cert.identity_id,
            key_path.display()
        );
    } else if gate.device_identity_id.is_some() {
        return Err("Device identity metadata is missing; run `login` again.".into());
    }
    let server_label = format!("{}:{}", gate.server, gate.port);

    let tunnel = gate::manager::TunnelManager::new();
    tunnel.set(gate).await;
    let shared = tunnel.shared_config();

    let domains_list = resolve_domains(&mut store, opts).await;
    let bypass = store.get().bypass_domains.clone();

    // HTTP proxy. Bound to loopback unless --bind was given.
    let router = proxy::router::DomainRouter::new(domains_list.clone(), bypass.clone());
    let mut http = proxy::server::ProxyServer::new(opts.http_port, router, shared.clone());
    http.set_bind(&opts.bind);
    http.start().await?;

    // SOCKS5 (TCP + UDP). Shares the HTTP proxy's live router so the direct
    // bypass list also applies to SOCKS5 TCP and UDP connections.
    proxy::socks5::set_gaming_mode(store.get().gaming_mode);
    let mut socks = proxy::socks5::Socks5Server::new(opts.socks_port, shared.clone());
    socks.set_bind(&opts.bind);
    socks.set_router(http.router());
    socks.start().await?;

    fs::write(&opts.pid_file, std::process::id().to_string())?;

    info!(
        "Ready — tunnel {}, HTTP proxy {}:{}, SOCKS5 {}:{}, {} domains",
        server_label,
        opts.bind,
        opts.http_port,
        opts.bind,
        opts.socks_port,
        domains_list.len()
    );
    if opts.bind == "0.0.0.0" || opts.bind == "::" {
        warn!("Listening on all interfaces with NO authentication — restrict with a firewall");
    }

    // Refresh the domain list every 60 minutes without interrupting traffic.
    let http_shared = Arc::new(RwLock::new(http));
    let refresh_handle = {
        let http_ref = http_shared.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(60 * 60)).await;
                match domains::fetcher::fetch_domains().await {
                    Ok(list) if !list.is_empty() => {
                        info!("Refreshed domain list ({} entries)", list.len());
                        http_ref.read().await.set_domains(list).await;
                    }
                    Ok(_) => warn!("Domain refresh returned an empty list"),
                    Err(e) => warn!("Domain refresh failed: {}", e),
                }
            }
        })
    };

    // Wait for a termination signal, then shut down cleanly.
    #[cfg(unix)]
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        _ = async {
            #[cfg(unix)]
            {
                sigterm.recv().await;
            }
            #[cfg(not(unix))]
            {
                std::future::pending::<()>().await;
            }
        } => {}
        _ = tokio::signal::ctrl_c() => {}
    }

    refresh_handle.abort();
    http_shared.write().await.stop().await?;
    socks.stop().await?;
    tunnel.clear().await;
    let _ = fs::remove_file(&opts.pid_file);
    info!("HaioPass Server stopped");
    Ok(())
}

#[tokio::main]
async fn main() {
    let (command, positional, opts) = match parse_args() {
        Ok(v) => v,
        Err(e) => {
            eprintln!("haipass-server: {}", e);
            std::process::exit(2);
        }
    };

    let result = match command.as_str() {
        "help" => {
            print!("{}", HELP);
            Ok(())
        }
        "login" => cmd_login(&opts).await,
        "logout" => cmd_logout(&opts).await,
        "bypass" => cmd_bypass(&opts, &positional),
        "set-key" => cmd_set_key(&opts, &positional).await,
        "show-config" => cmd_show_config(&opts),
        "status" => cmd_status(&opts),
        "stop" => cmd_stop(&opts).await,
        "start" => cmd_start(&opts).await,
        "run" => cmd_run(&opts).await,
        other => Err(CliError(format!(
            "unknown command: {}\n\nRun `haipass-server --help`.",
            other
        ))),
    };

    if let Err(e) = result {
        eprintln!("haipass-server: {}", e);
        std::process::exit(1);
    }
}

#[cfg(test)]
mod server_tests {
    use super::*;

    #[test]
    fn bypass_domain_list_normalizes_and_drops_invalid_entries() {
        let list =
            parse_domain_list("https://API.Example.com/path, *.foo.test, bad domain, x.com:443");
        assert_eq!(list, vec!["api.example.com", "foo.test", "x.com"]);
    }

    #[test]
    fn merge_domains_deduplicates_case_insensitively() {
        let mut target = vec!["example.com".to_string()];
        merge_domains(
            &mut target,
            &["EXAMPLE.com".to_string(), "another.com".to_string()],
        );
        assert_eq!(target, vec!["example.com", "another.com"]);
    }

    #[test]
    fn device_key_path_is_scoped_by_identity() {
        let path = device_key_path(Path::new("/var/lib/haipass-server"), "p_acc-1");
        assert_eq!(
            path,
            PathBuf::from("/var/lib/haipass-server/device-p_acc-1.key")
        );
    }
}
