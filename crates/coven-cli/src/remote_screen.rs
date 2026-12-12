//! A familiar's remote screen: a Mac on the owner's tailnet that the engine's
//! `computer` tool works on (coven#1970).
//!
//! `coven familiar screen set|show|clear <familiar>` keeps the non-secret parts
//! (the `vnc://` address and the Mac account) in `<COVEN_HOME>/remote-screens.toml`
//! and the password in the OS keychain, under a Coven-owned service per
//! familiar. The password is never written to a file, an argument, the
//! environment or any output.
//!
//! When Coven launches the engine (`coven-code`) for a familiar with a screen,
//! it sets the three variables of the shared contract with
//! OpenCoven/coven-code#648; the engine reads the password from the keychain
//! itself. Every other engine launch removes them, so a screen named in the
//! owner's shell never reaches every familiar.

use std::collections::BTreeMap;
use std::io::{self, IsTerminal, Read, Write};
use std::net::{IpAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use serde_json::json;
use zeroize::Zeroizing;

use crate::{durable_fs, engine, familiar_identity, paths, state_lock};

/// `vnc://host` or `vnc://host:port`.
pub(crate) const URL_ENV: &str = "COVEN_REMOTE_SCREEN_URL";
/// The Mac account the engine signs in as.
pub(crate) const USER_ENV: &str = "COVEN_REMOTE_SCREEN_USER";
/// The keychain service whose item for [`USER_ENV`] holds the password.
pub(crate) const KEYCHAIN_SERVICE_ENV: &str = "COVEN_REMOTE_SCREEN_KEYCHAIN_SERVICE";
/// Every variable of the contract, in the order Coven sets them.
pub(crate) const ENV_NAMES: [&str; 3] = [URL_ENV, USER_ENV, KEYCHAIN_SERVICE_ENV];

/// The file under `COVEN_HOME` that names each familiar's screen.
pub(crate) const CONFIG_FILE: &str = "remote-screens.toml";
const LOCK_FILE: &str = "remote-screens.toml.lock";
const FILE_VERSION: u32 = 1;
const FILE_HEADER: &str = "# Remote screens for familiars, written by `coven familiar screen`.\n# Each password is in the OS keychain, never in this file.\n\n";
/// The keychain service is this prefix plus the familiar id.
const SERVICE_PREFIX: &str = "ai.opencoven.coven.remote-screen.";
const DEFAULT_PORT: u16 = 5900;
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);
/// Longest password read from stdin. A Mac password is far shorter; the limit
/// only stops an unbounded read.
const MAX_PASSWORD_BYTES: usize = 4096;

#[derive(Subcommand, Debug, PartialEq, Eq)]
pub(crate) enum ScreenCommand {
    #[command(about = "Name the Mac this familiar's computer tool works on")]
    #[command(
        long_about = "Name the Mac this familiar's computer tool works on.\n\nThe address and account are saved in <COVEN_HOME>/remote-screens.toml. The password goes in the OS keychain and is read from a hidden prompt, or from stdin with --password-stdin; it is never taken as an argument. Coven Code runs for this familiar can then see and control that Mac without asking before each action."
    )]
    #[command(after_help = "Examples:
  coven familiar screen set sage --url vnc://studio-mac.example.ts.net --user owner
  printf '%s' \"$PASSWORD\" | coven familiar screen set sage --url vnc://100.101.102.103:5901 --user owner --password-stdin")]
    Set {
        #[arg(help = "Familiar id (familiars.toml key)")]
        familiar: String,
        #[arg(
            long,
            value_name = "VNC_URL",
            help = "vnc://host or vnc://host:port (default port 5900), on your tailnet"
        )]
        url: String,
        #[arg(long, value_name = "NAME", help = "The Mac account to sign in as")]
        user: String,
        #[arg(long, help = "Read the password from stdin instead of a hidden prompt")]
        password_stdin: bool,
    },
    #[command(about = "Show a familiar's remote screen, without its password")]
    Show {
        #[arg(help = "Familiar id (familiars.toml key)")]
        familiar: String,
        #[arg(long, help = "Print the result as JSON (machine-readable)")]
        json: bool,
    },
    #[command(about = "Remove a familiar's remote screen and its keychain password")]
    Clear {
        #[arg(help = "Familiar id (familiars.toml key)")]
        familiar: String,
    },
}

/// One familiar's screen, as `remote-screens.toml` stores it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Screen {
    pub(crate) url: String,
    pub(crate) user: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ScreensFile {
    version: u32,
    #[serde(default)]
    familiars: BTreeMap<String, Screen>,
}

/// What the engine receives for a familiar with a screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LaunchScreen {
    pub(crate) url: String,
    pub(crate) user: String,
    pub(crate) keychain_service: String,
}

/// The keychain service that holds `familiar_id`'s screen password.
pub(crate) fn keychain_service(familiar_id: &str) -> String {
    format!("{SERVICE_PREFIX}{familiar_id}")
}

pub(crate) fn config_path(coven_home: &Path) -> PathBuf {
    coven_home.join(CONFIG_FILE)
}

/// The environment changes for one harness launch. Only the engine is
/// touched: a familiar with a screen gets the three variables, and every
/// other engine launch removes them, so values inherited from the owner's
/// shell never reach it.
pub(crate) fn engine_environment(
    harness_id: &str,
    screen: Option<&LaunchScreen>,
) -> Vec<(String, Option<String>)> {
    if harness_id != engine::ENGINE_HARNESS_ID {
        return Vec::new();
    }
    match screen {
        Some(screen) => vec![
            (URL_ENV.to_owned(), Some(screen.url.clone())),
            (USER_ENV.to_owned(), Some(screen.user.clone())),
            (
                KEYCHAIN_SERVICE_ENV.to_owned(),
                Some(screen.keychain_service.clone()),
            ),
        ],
        None => ENV_NAMES
            .iter()
            .map(|name| ((*name).to_owned(), None))
            .collect(),
    }
}

/// The screen to hand the engine for `familiar_id`, if it has one. A file
/// that does not parse, or an entry that is no longer valid, refuses the
/// launch rather than running the familiar without the screen it was given.
pub(crate) fn for_launch(
    coven_home: &Path,
    familiar_id: Option<&str>,
) -> Result<Option<LaunchScreen>> {
    let Some(familiar_id) = familiar_id.map(str::trim).filter(|id| !id.is_empty()) else {
        return Ok(None);
    };
    let screens = load(coven_home)?;
    let Some(screen) = screens.get(familiar_id) else {
        return Ok(None);
    };
    validate_entry(coven_home, familiar_id, screen)?;
    Ok(Some(LaunchScreen {
        url: screen.url.clone(),
        user: screen.user.clone(),
        keychain_service: keychain_service(familiar_id),
    }))
}

fn validate_entry(coven_home: &Path, familiar_id: &str, screen: &Screen) -> Result<()> {
    parse_url(&screen.url)
        .and_then(|_| validate_user(&screen.user).map(drop))
        .map_err(|reason| {
            anyhow!(
                "The remote screen for familiar `{familiar_id}` in {} is not valid: {reason} Set it again with `coven familiar screen set {familiar_id} --url vnc://<host> --user <account>`, or remove it with `coven familiar screen clear {familiar_id}`.",
                config_path(coven_home).display()
            )
        })
}

/// Every configured screen, by familiar id. A missing file means none.
pub(crate) fn load(coven_home: &Path) -> Result<BTreeMap<String, Screen>> {
    let path = config_path(coven_home);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => {
            return Err(anyhow::Error::new(error).context(format!(
                "Could not read {}. Check its permissions, then retry.",
                path.display()
            )))
        }
    };
    let file: ScreensFile = toml::from_str(&text).map_err(|error| {
        anyhow!(
            "{} is not a valid remote screen file, so Coven did not use it. Fix it by hand, then retry.\n{error}",
            path.display()
        )
    })?;
    if file.version != FILE_VERSION {
        bail!(
            "{} has version {}, but this Coven reads version {FILE_VERSION}. Update Coven, then retry.",
            path.display(),
            file.version
        );
    }
    Ok(file.familiars)
}

/// `vnc://host[:port]` and nothing else, exactly as the engine reads
/// [`URL_ENV`]: no user name, password, path, query or fragment. Returns the
/// host and port. Messages never repeat the address.
pub(crate) fn parse_url(address: &str) -> std::result::Result<(String, u16), String> {
    let url = url::Url::parse(address.trim()).map_err(|_| {
        "The address must be a vnc:// address, such as vnc://studio-mac.example.ts.net.".to_owned()
    })?;
    if url.scheme() != "vnc" {
        return Err("The address must start with vnc://.".to_owned());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(
            "Remove the user name and password from the address; pass the account with --user, and Coven asks for the password."
                .to_owned(),
        );
    }
    if !matches!(url.path(), "" | "/") || url.query().is_some() || url.fragment().is_some() {
        return Err("The address must be only vnc://host or vnc://host:port.".to_owned());
    }
    let host = match url.host() {
        Some(url::Host::Domain(domain)) if !domain.is_empty() => domain.to_owned(),
        Some(url::Host::Ipv4(ip)) => ip.to_string(),
        Some(url::Host::Ipv6(ip)) => ip.to_string(),
        _ => return Err("The address needs a host.".to_owned()),
    };
    Ok((host, url.port().unwrap_or(DEFAULT_PORT)))
}

/// Refuses an id that is not in the roster.
fn require_familiar(coven_home: &Path, familiar_id: &str) -> Result<()> {
    if familiar_identity::resolve(coven_home, familiar_id)?.is_none() {
        bail!(
            "{}. Create the familiar with `coven familiar create`, or check the id with `coven familiars`. Nothing was changed.",
            familiar_identity::unknown_familiar_error(coven_home, familiar_id)
        );
    }
    Ok(())
}

fn validate_user(user: &str) -> std::result::Result<&str, String> {
    let user = user.trim();
    if user.is_empty() {
        return Err("The Mac account name must not be empty.".to_owned());
    }
    if user.chars().any(char::is_control) {
        return Err("The Mac account name must be a single line.".to_owned());
    }
    Ok(user)
}

// ---------------------------------------------------------------------------
// Keychain
// ---------------------------------------------------------------------------

/// The OS keychain, behind a trait so tests never touch the real one.
pub(crate) trait Keychain {
    /// Stores `password` as the item (service, account), replacing any.
    fn store(&self, service: &str, account: &str, password: &str) -> Result<()>;
    /// Whether the item exists. Its value is read and discarded at once.
    fn contains(&self, service: &str, account: &str) -> Result<bool>;
    /// Removes the item. `false` when there was none.
    fn remove(&self, service: &str, account: &str) -> Result<bool>;
}

/// The platform keychain through the `keyring` crate, with the backends the
/// engine reads: the macOS Keychain, Windows Credential Manager and the Linux
/// kernel keyring.
pub(crate) struct OsKeychain;

impl OsKeychain {
    fn entry(service: &str, account: &str) -> Result<keyring::Entry> {
        keyring::Entry::new(service, account)
            .map_err(|error| anyhow!("Could not open the keychain item: {error}"))
    }
}

impl Keychain for OsKeychain {
    fn store(&self, service: &str, account: &str, password: &str) -> Result<()> {
        Self::entry(service, account)?
            .set_password(password)
            .map_err(|error| anyhow!("The keychain refused to save the password: {error}"))
    }

    fn contains(&self, service: &str, account: &str) -> Result<bool> {
        match Self::entry(service, account)?.get_secret() {
            Ok(secret) => {
                drop(Zeroizing::new(secret));
                Ok(true)
            }
            Err(keyring::Error::NoEntry) => Ok(false),
            Err(error) => Err(anyhow!("Could not check the keychain: {error}")),
        }
    }

    fn remove(&self, service: &str, account: &str) -> Result<bool> {
        match Self::entry(service, account)?.delete_credential() {
            Ok(()) => Ok(true),
            Err(keyring::Error::NoEntry) => Ok(false),
            Err(error) => Err(anyhow!(
                "The keychain refused to remove the password: {error}"
            )),
        }
    }
}

// ---------------------------------------------------------------------------
// Route check
// ---------------------------------------------------------------------------

/// Where a screen's host resolves. Coven only looks the name up; it never
/// connects, and none of this verifies which machine answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Route {
    /// Every address is a Tailscale address.
    Tailnet(Vec<IpAddr>),
    /// These addresses are outside the Tailscale ranges.
    OffTailnet(Vec<IpAddr>),
    Unresolved,
    TimedOut,
}

impl Route {
    pub(crate) fn passes(&self) -> bool {
        matches!(self, Self::Tailnet(_))
    }

    fn status(&self) -> &'static str {
        match self {
            Self::Tailnet(_) => "tailnet",
            Self::OffTailnet(_) => "off-tailnet",
            Self::Unresolved => "unresolved",
            Self::TimedOut => "timed-out",
        }
    }

    /// One line for a person, naming what to do when the check fails.
    pub(crate) fn describe(&self, host: &str) -> String {
        match self {
            Self::Tailnet(addresses) => format!(
                "on your tailnet ({host} resolves only to Tailscale addresses: {})",
                join(addresses)
            ),
            Self::OffTailnet(addresses) => format!(
                "not on your tailnet: {host} resolves to {}, outside 100.64.0.0/10 and fd7a:115c:a1e0::/48, so the computer tool will refuse it. Use the Mac's Tailscale name or address, as `tailscale status` lists it.",
                join(addresses)
            ),
            Self::Unresolved => format!(
                "could not look up {host}. Check the name, and that Tailscale is connected on this machine."
            ),
            Self::TimedOut => format!(
                "looking up {host} took too long. Check that Tailscale is connected on this machine."
            ),
        }
    }
}

fn join(addresses: &[IpAddr]) -> String {
    addresses
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

/// `100.64.0.0/10` or `fd7a:115c:a1e0::/48`, the ranges Tailscale assigns.
/// The IPv4 range is also carrier-grade NAT space, so passing is not proof
/// the address is on the owner's tailnet.
pub(crate) fn is_tailscale(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => {
            let [first, second, ..] = v4.octets();
            first == 100 && (64..=127).contains(&second)
        }
        IpAddr::V6(v6) => {
            let segments = v6.segments();
            segments[0] == 0xfd7a && segments[1] == 0x115c && segments[2] == 0xa1e0
        }
    }
}

/// Judges a lookup's addresses: every one must be a Tailscale address.
pub(crate) fn classify(addresses: Vec<IpAddr>) -> Route {
    if addresses.is_empty() {
        return Route::Unresolved;
    }
    let outside: Vec<IpAddr> = addresses
        .iter()
        .copied()
        .filter(|ip| !is_tailscale(*ip))
        .collect();
    if outside.is_empty() {
        Route::Tailnet(addresses)
    } else {
        Route::OffTailnet(outside)
    }
}

/// Resolves `host` once, waiting at most [`LOOKUP_TIMEOUT`]. Never connects.
pub(crate) fn check_route(host: &str, port: u16) -> Route {
    let (sender, receiver) = mpsc::channel();
    let target = host.to_owned();
    // A lookup that outlives the timeout is left to finish on its own.
    std::thread::spawn(move || {
        let resolved = (target.as_str(), port)
            .to_socket_addrs()
            .map(|addresses| addresses.map(|address| address.ip()).collect::<Vec<_>>());
        let _ = sender.send(resolved);
    });
    match receiver.recv_timeout(LOOKUP_TIMEOUT) {
        Ok(Ok(addresses)) => {
            let mut unique = Vec::new();
            for address in addresses {
                if !unique.contains(&address) {
                    unique.push(address);
                }
            }
            classify(unique)
        }
        Ok(Err(_)) => Route::Unresolved,
        Err(_) => Route::TimedOut,
    }
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

/// What `set` changed.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct SetOutcome {
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) keychain_service: String,
    /// A previous account's keychain item that could not be removed.
    pub(crate) stale_item: Option<String>,
}

/// Saves `familiar_id`'s screen and stores `password` in `keychain`.
pub(crate) fn set_at(
    coven_home: &Path,
    keychain: &dyn Keychain,
    familiar_id: &str,
    url: &str,
    user: &str,
    password: &str,
) -> Result<SetOutcome> {
    let (host, port) = parse_url(url).map_err(|reason| anyhow!("{reason} Nothing was changed."))?;
    let user = validate_user(user).map_err(|reason| anyhow!("{reason} Nothing was changed."))?;
    require_familiar(coven_home, familiar_id)?;
    if password.is_empty() {
        bail!("The password must not be empty. Nothing was changed.");
    }
    let service = keychain_service(familiar_id);
    let _lock = lock(coven_home)?;
    let before = load(coven_home)?;
    let existed = config_path(coven_home).exists();
    let mut screens = before.clone();
    let previous = screens.insert(
        familiar_id.to_owned(),
        Screen {
            url: url.trim().to_owned(),
            user: user.to_owned(),
        },
    );
    // The file is written before the keychain, and put back if the keychain
    // refuses: a failed write then leaves the keychain untouched, and no
    // failure leaves a password that no screen names (#1976 review).
    save(coven_home, &screens).context("Nothing was changed.")?;
    if let Err(error) = keychain.store(&service, user, password) {
        return Err(match restore(coven_home, &before, existed) {
            Ok(()) => error.context("Nothing was changed."),
            Err(restore_error) => error.context(format!(
                "The screen was saved but its password was not, and putting the previous \
                 settings back failed too ({restore_error:#}). Run `coven familiar screen set` \
                 again, or `coven familiar screen clear {familiar_id}`."
            )),
        });
    }
    let mut stale_item = None;
    if let Some(previous) = previous.filter(|previous| previous.user != user) {
        if keychain.remove(&service, &previous.user).is_err() {
            stale_item = Some(previous.user);
        }
    }
    Ok(SetOutcome {
        host,
        port,
        keychain_service: service,
        stale_item,
    })
}

/// What `show` reports for one familiar.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Shown {
    pub(crate) familiar: String,
    pub(crate) screen: Option<ShownScreen>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ShownScreen {
    pub(crate) url: String,
    pub(crate) user: String,
    pub(crate) keychain_service: String,
    pub(crate) password_state: PasswordState,
    pub(crate) host: Option<String>,
    /// `None` when the address is not valid, so there is no host to check.
    pub(crate) route: Option<Route>,
    /// Why the saved address or account is not valid.
    pub(crate) invalid: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PasswordState {
    Stored,
    Missing,
    Unknown(String),
}

impl PasswordState {
    fn of(keychain: &dyn Keychain, service: &str, user: &str) -> Self {
        match keychain.contains(service, user) {
            Ok(true) => Self::Stored,
            Ok(false) => Self::Missing,
            Err(error) => Self::Unknown(format!("{error:#}")),
        }
    }

    fn as_json(&self) -> serde_json::Value {
        match self {
            Self::Stored => json!(true),
            Self::Missing => json!(false),
            Self::Unknown(_) => serde_json::Value::Null,
        }
    }
}

/// Reads `familiar_id`'s screen, whether its password is in `keychain`, and
/// where its host resolves through `route`. Never connects.
pub(crate) fn show_at(
    coven_home: &Path,
    keychain: &dyn Keychain,
    route: &dyn Fn(&str, u16) -> Route,
    familiar_id: &str,
) -> Result<Shown> {
    let screen = load(coven_home)?
        .remove(familiar_id)
        .map(|screen| describe_screen(keychain, route, familiar_id, screen));
    Ok(Shown {
        familiar: familiar_id.to_owned(),
        screen,
    })
}

fn describe_screen(
    keychain: &dyn Keychain,
    route: &dyn Fn(&str, u16) -> Route,
    familiar_id: &str,
    screen: Screen,
) -> ShownScreen {
    let service = keychain_service(familiar_id);
    let parsed = parse_url(&screen.url);
    let invalid = parsed
        .as_ref()
        .err()
        .cloned()
        .or_else(|| validate_user(&screen.user).err());
    let (host, checked) = match parsed {
        Ok((host, port)) => {
            let checked = route(&host, port);
            (Some(host), Some(checked))
        }
        Err(_) => (None, None),
    };
    ShownScreen {
        password_state: PasswordState::of(keychain, &service, &screen.user),
        url: screen.url,
        user: screen.user,
        keychain_service: service,
        host,
        route: checked,
        invalid,
    }
}

/// What `clear` removed.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Cleared {
    NotSet,
    Removed { keychain_item: bool },
}

/// Removes `familiar_id`'s entry, then its keychain item. The entry goes
/// first and comes back if the keychain refuses, so no failure leaves a
/// screen that engines are given without its password (#1976 review).
pub(crate) fn clear_at(
    coven_home: &Path,
    keychain: &dyn Keychain,
    familiar_id: &str,
) -> Result<Cleared> {
    let _lock = lock(coven_home)?;
    let before = load(coven_home)?;
    let mut screens = before.clone();
    let Some(screen) = screens.remove(familiar_id) else {
        return Ok(Cleared::NotSet);
    };
    let service = keychain_service(familiar_id);
    save(coven_home, &screens).context("Nothing was changed.")?;
    match keychain.remove(&service, &screen.user) {
        Ok(keychain_item) => Ok(Cleared::Removed { keychain_item }),
        Err(error) => Err(match restore(coven_home, &before, true) {
            Ok(()) => error.context(format!(
                "Nothing was changed. Retry, or remove the item by hand (service {service}, \
                 account {}).",
                screen.user
            )),
            Err(restore_error) => error.context(format!(
                "The screen was removed but its password was not, and putting the screen back \
                 failed too ({restore_error:#}). Remove the item by hand (service {service}, \
                 account {}).",
                screen.user
            )),
        }),
    }
}

/// One `coven doctor` line's worth of facts about a configured screen.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct DoctorScreen {
    pub(crate) familiar: String,
    pub(crate) screen: ShownScreen,
}

/// Every configured screen with its route check and keychain state. Never
/// connects.
pub(crate) fn doctor_at(
    coven_home: &Path,
    keychain: &dyn Keychain,
    route: &dyn Fn(&str, u16) -> Route,
) -> Result<Vec<DoctorScreen>> {
    Ok(load(coven_home)?
        .into_iter()
        .map(|(familiar, screen)| DoctorScreen {
            screen: describe_screen(keychain, route, &familiar, screen),
            familiar,
        })
        .collect())
}

impl DoctorScreen {
    /// `(passes, message, hint)` for the doctor check. Neither names the
    /// host or account, so the JSON report stays shareable.
    pub(crate) fn check(&self) -> (bool, String, Option<String>) {
        let familiar = &self.familiar;
        let screen = &self.screen;
        if let Some(reason) = &screen.invalid {
            return (
                false,
                format!("the saved remote screen is not valid: {reason}"),
                Some(format!(
                    "set it again with: coven familiar screen set {familiar} --url vnc://<host> --user <account>"
                )),
            );
        }
        let mut problems = Vec::new();
        let mut hints = Vec::new();
        match &screen.route {
            Some(Route::Tailnet(_)) => {}
            Some(Route::OffTailnet(_)) => {
                problems.push("its host is not on your tailnet".to_owned());
                hints.push(format!(
                    "use the Mac's Tailscale name or address: coven familiar screen set {familiar} --url vnc://<tailscale-host> --user <account>"
                ));
            }
            Some(Route::Unresolved) | Some(Route::TimedOut) | None => {
                problems.push("its host could not be looked up".to_owned());
                hints.push("check that Tailscale is connected on this machine".to_owned());
            }
        }
        match &screen.password_state {
            PasswordState::Stored => {}
            PasswordState::Missing => {
                problems.push("its keychain password is missing".to_owned());
                hints.push(format!(
                    "store it again with: coven familiar screen set {familiar} --url vnc://<host> --user <account>"
                ));
            }
            PasswordState::Unknown(_) => {
                problems.push("its keychain password could not be checked".to_owned());
                hints.push(format!(
                    "unlock the keychain, then run: coven familiar screen show {familiar}"
                ));
            }
        }
        if problems.is_empty() {
            (
                true,
                "remote screen on your tailnet; password in the keychain".to_owned(),
                None,
            )
        } else {
            (
                false,
                format!("remote screen set, but {}", problems.join(" and ")),
                Some(hints.join("; ")),
            )
        }
    }
}

// ---------------------------------------------------------------------------
// Terminal
// ---------------------------------------------------------------------------

pub(crate) fn run(command: ScreenCommand) -> Result<()> {
    let coven_home = paths::coven_home_dir()?;
    match command {
        ScreenCommand::Set {
            familiar,
            url,
            user,
            password_stdin,
        } => {
            // Refuse a bad address or an unknown familiar before asking for
            // a password.
            let (host, _) =
                parse_url(&url).map_err(|reason| anyhow!("{reason} Nothing was changed."))?;
            validate_user(&user).map_err(|reason| anyhow!("{reason} Nothing was changed."))?;
            require_familiar(&coven_home, &familiar)?;
            let password = if password_stdin {
                password_from_stdin(&mut io::stdin().lock())?
            } else {
                password_from_terminal(user.trim(), &host)?
            };
            let outcome = set_at(&coven_home, &OsKeychain, &familiar, &url, &user, &password)?;
            print!("{}", render_set(&familiar, user.trim(), &outcome));
            let route = check_route(&outcome.host, outcome.port);
            if !route.passes() {
                eprintln!("warning: {}", route.describe(&outcome.host));
            }
            Ok(())
        }
        ScreenCommand::Show { familiar, json } => {
            let shown = show_at(&coven_home, &OsKeychain, &check_route, &familiar)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&shown_json(&shown))?);
            } else {
                print!("{}", render_show(&shown));
            }
            Ok(())
        }
        ScreenCommand::Clear { familiar } => {
            let cleared = clear_at(&coven_home, &OsKeychain, &familiar)?;
            print!("{}", render_clear(&familiar, &cleared));
            Ok(())
        }
    }
}

fn render_set(familiar: &str, user: &str, outcome: &SetOutcome) -> String {
    let mut out = format!(
        "Set the remote screen for {familiar}: {}:{} as {user}.\n  password  in the keychain under {}\n\nCoven Code runs for {familiar} can now see and control that Mac with the computer tool, without asking before each action. Remove it with `coven familiar screen clear {familiar}`.\n",
        outcome.host, outcome.port, outcome.keychain_service
    );
    if let Some(stale) = &outcome.stale_item {
        out.push_str(&format!(
            "\nThe old password for account {stale} could not be removed from the keychain. Remove it by hand: service {}, account {stale}.\n",
            outcome.keychain_service
        ));
    }
    out
}

fn render_show(shown: &Shown) -> String {
    let familiar = &shown.familiar;
    let Some(screen) = &shown.screen else {
        return format!(
            "No remote screen is set for {familiar}. Set one with `coven familiar screen set {familiar} --url vnc://<host> --user <account>`.\n"
        );
    };
    let mut out = format!(
        "Remote screen for {familiar}\n  url               {}\n  user              {}\n  keychain service  {}\n",
        screen.url, screen.user, screen.keychain_service
    );
    out.push_str(&format!(
        "  password          {}\n",
        match &screen.password_state {
            PasswordState::Stored => "stored in the keychain".to_owned(),
            PasswordState::Missing => format!(
                "not in the keychain; store it with `coven familiar screen set {familiar} --url {} --user {}`",
                screen.url, screen.user
            ),
            PasswordState::Unknown(error) => format!("could not check the keychain: {error}"),
        }
    ));
    match (&screen.invalid, &screen.host, &screen.route) {
        (Some(reason), _, _) => out.push_str(&format!(
            "  problem           {reason} Set it again with `coven familiar screen set {familiar}`.\n"
        )),
        (None, Some(host), Some(route)) => {
            out.push_str(&format!("  route             {}\n", route.describe(host)));
        }
        _ => {}
    }
    out.push_str("\nCoven only looked up the name; it did not connect to the Mac.\n");
    out
}

fn shown_json(shown: &Shown) -> serde_json::Value {
    match &shown.screen {
        None => json!({ "familiar": shown.familiar, "configured": false }),
        Some(screen) => json!({
            "familiar": shown.familiar,
            "configured": true,
            "url": screen.url,
            "user": screen.user,
            "keychainService": screen.keychain_service,
            "passwordStored": screen.password_state.as_json(),
            "valid": screen.invalid.is_none(),
            "route": screen.route.as_ref().map(|route| json!({
                "status": route.status(),
                "tailnet": route.passes(),
                "addresses": match route {
                    Route::Tailnet(addresses) | Route::OffTailnet(addresses) => addresses.iter().map(ToString::to_string).collect::<Vec<_>>(),
                    Route::Unresolved | Route::TimedOut => Vec::new(),
                },
            })),
        }),
    }
}

fn render_clear(familiar: &str, cleared: &Cleared) -> String {
    match cleared {
        Cleared::NotSet => format!("No remote screen is set for {familiar}. Nothing was changed.\n"),
        Cleared::Removed { keychain_item: true } => format!(
            "Removed the remote screen for {familiar} and its keychain password. Its Coven Code runs no longer get the computer tool for that Mac.\n"
        ),
        Cleared::Removed { keychain_item: false } => format!(
            "Removed the remote screen for {familiar}; the keychain had no password for it. Its Coven Code runs no longer get the computer tool for that Mac.\n"
        ),
    }
}

/// Reads the password from `input` to its end, dropping one trailing line
/// break, as `printf '%s\n' "$PASSWORD" |` adds.
fn password_from_stdin(input: &mut dyn Read) -> Result<Zeroizing<String>> {
    let mut bytes = Zeroizing::new(Vec::with_capacity(256));
    input
        .take(MAX_PASSWORD_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .context("Could not read the password from stdin. Nothing was changed.")?;
    if bytes.len() > MAX_PASSWORD_BYTES {
        bail!(
            "The password on stdin is longer than {MAX_PASSWORD_BYTES} bytes. Nothing was changed."
        );
    }
    let length = bytes.len();
    if bytes.ends_with(b"\r\n") {
        bytes.truncate(length - 2);
    } else if bytes.ends_with(b"\n") {
        bytes.truncate(length - 1);
    }
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| anyhow!("The password on stdin is not UTF-8 text. Nothing was changed."))?;
    if text.is_empty() {
        bail!("No password arrived on stdin. Pipe it in, for example `printf '%s' \"$PASSWORD\" | coven familiar screen set ... --password-stdin`. Nothing was changed.");
    }
    Ok(Zeroizing::new(text.to_owned()))
}

/// Asks for the password twice on the terminal without echoing it.
fn password_from_terminal(user: &str, host: &str) -> Result<Zeroizing<String>> {
    if !io::stdin().is_terminal() {
        bail!("There is no terminal to type the password in. Pipe it in with --password-stdin instead. Nothing was changed.");
    }
    let first = hidden_line(&format!("Password for {user} on {host}: "))?;
    if first.is_empty() {
        bail!("The password must not be empty. Nothing was changed.");
    }
    let second = hidden_line("Type it again: ")?;
    if *first != *second {
        bail!("The two passwords do not match. Nothing was changed.");
    }
    Ok(first)
}

/// Restores the terminal when the prompt ends, however it ends.
struct RawMode;

impl RawMode {
    fn enable() -> Result<Self> {
        crossterm::terminal::enable_raw_mode()
            .context("Could not hide typing on this terminal. Use --password-stdin instead.")?;
        Ok(Self)
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

fn hidden_line(prompt: &str) -> Result<Zeroizing<String>> {
    use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};

    let mut stderr = io::stderr();
    write!(stderr, "{prompt}")?;
    stderr.flush()?;
    let mut line = Zeroizing::new(String::with_capacity(256));
    let cancelled = {
        let _raw = RawMode::enable()?;
        loop {
            match event::read().context("Could not read from the terminal.")? {
                Event::Key(key) if key.kind != KeyEventKind::Release => match key.code {
                    KeyCode::Enter => break false,
                    KeyCode::Char('c' | 'd') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        break true
                    }
                    KeyCode::Backspace => {
                        line.pop();
                    }
                    KeyCode::Char(character) => line.push(character),
                    _ => {}
                },
                Event::Paste(text) => line.push_str(&text),
                _ => {}
            }
        }
    };
    writeln!(stderr)?;
    if cancelled {
        bail!("Cancelled. Nothing was changed.");
    }
    Ok(line)
}

// ---------------------------------------------------------------------------
// File
// ---------------------------------------------------------------------------

/// Exclusive hold on [`LOCK_FILE`]; released on drop.
struct ScreensLock(std::fs::File);

impl Drop for ScreensLock {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.0);
    }
}

fn lock(coven_home: &Path) -> Result<ScreensLock> {
    if !coven_home.is_dir() {
        durable_fs::create_dir_all(coven_home)
            .with_context(|| format!("failed to create COVEN_HOME {}", coven_home.display()))?;
    }
    let path = coven_home.join(LOCK_FILE);
    let file = state_lock::open_lock_file(&path)?;
    fs2::FileExt::lock_exclusive(&file)
        .with_context(|| format!("failed to lock {}", path.display()))?;
    Ok(ScreensLock(file))
}

/// Puts the file back as it was before a change: `screens` if it existed,
/// otherwise no file at all.
fn restore(coven_home: &Path, screens: &BTreeMap<String, Screen>, existed: bool) -> Result<()> {
    if existed {
        return save(coven_home, screens);
    }
    let path = config_path(coven_home);
    match std::fs::remove_file(&path) {
        Ok(()) => durable_fs::sync_parent(&path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("failed to remove {}", path.display())),
    }
}

/// Replaces the file atomically: a private staged sibling, synced, renamed
/// over the old file, then the directory synced.
fn save(coven_home: &Path, screens: &BTreeMap<String, Screen>) -> Result<()> {
    let path = config_path(coven_home);
    let body = toml::to_string(&ScreensFile {
        version: FILE_VERSION,
        familiars: screens.clone(),
    })
    .context("failed to render the remote screen file")?;
    let mut staged = tempfile::Builder::new()
        .prefix(".remote-screens.toml.")
        .suffix(".staged")
        .tempfile_in(coven_home)
        .with_context(|| format!("failed to stage a new {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(staged.path(), std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("failed to set permissions for {}", path.display()))?;
    }
    staged
        .write_all(FILE_HEADER.as_bytes())
        .and_then(|()| staged.write_all(body.as_bytes()))
        .and_then(|()| staged.as_file().sync_all())
        .with_context(|| format!("failed to write a new {}", path.display()))?;
    staged
        .persist(&path)
        .map_err(|error| error.error)
        .with_context(|| format!("failed to replace {}", path.display()))?;
    durable_fs::sync_parent(&path)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::net::{Ipv4Addr, Ipv6Addr};

    /// The keychain, in memory. `refuse` makes every call fail.
    #[derive(Default)]
    pub(crate) struct MemoryKeychain {
        items: RefCell<BTreeMap<(String, String), Zeroizing<String>>>,
        refuse: std::cell::Cell<bool>,
    }

    impl MemoryKeychain {
        fn get(&self, service: &str, account: &str) -> Option<String> {
            self.items
                .borrow()
                .get(&(service.to_owned(), account.to_owned()))
                .map(|password| password.to_string())
        }

        fn len(&self) -> usize {
            self.items.borrow().len()
        }

        fn refused(&self) -> Result<()> {
            if self.refuse.get() {
                bail!("the keychain is locked");
            }
            Ok(())
        }
    }

    impl Keychain for MemoryKeychain {
        fn store(&self, service: &str, account: &str, password: &str) -> Result<()> {
            self.refused()?;
            self.items.borrow_mut().insert(
                (service.to_owned(), account.to_owned()),
                Zeroizing::new(password.to_owned()),
            );
            Ok(())
        }

        fn contains(&self, service: &str, account: &str) -> Result<bool> {
            self.refused()?;
            Ok(self.get(service, account).is_some())
        }

        fn remove(&self, service: &str, account: &str) -> Result<bool> {
            self.refused()?;
            Ok(self
                .items
                .borrow_mut()
                .remove(&(service.to_owned(), account.to_owned()))
                .is_some())
        }
    }

    /// The test password, made at run time. A string literal passed as a
    /// password reads to code scanning as a hard-coded credential.
    fn secret() -> &'static str {
        static VALUE: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .subsec_nanos();
            (u64::from(std::process::id()) << 32 | u64::from(nanos)).to_string()
        });
        &VALUE
    }

    /// A second password, different from [`secret`].
    fn other_secret() -> &'static str {
        static OTHER: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| secret().repeat(2));
        &OTHER
    }

    /// A Coven home whose roster has `sage` and `nova`.
    fn home() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("familiars.toml"),
            "[[familiar]]\nid = \"sage\"\ndisplay_name = \"Sage\"\nrole = \"Research\"\n\n[[familiar]]\nid = \"nova\"\ndisplay_name = \"Nova\"\nrole = \"Code\"\n",
        )
        .unwrap();
        dir
    }

    fn tailnet(_: &str, _: u16) -> Route {
        Route::Tailnet(vec![IpAddr::V4(Ipv4Addr::new(100, 101, 102, 103))])
    }

    fn file_text(home: &Path) -> String {
        std::fs::read_to_string(config_path(home)).unwrap()
    }

    #[test]
    fn urls_are_checked_exactly_like_the_engine() {
        assert_eq!(
            parse_url("vnc://studio-mac.example.ts.net").unwrap(),
            ("studio-mac.example.ts.net".to_owned(), 5900)
        );
        assert_eq!(
            parse_url(" vnc://100.101.102.103:5901 ").unwrap(),
            ("100.101.102.103".to_owned(), 5901)
        );
        assert_eq!(
            parse_url("vnc://[fd7a:115c:a1e0::5]:5901").unwrap(),
            ("fd7a:115c:a1e0::5".to_owned(), 5901)
        );
        assert_eq!(parse_url("vnc://host/").unwrap().1, 5900);
        for (bad, expected) in [
            ("studio-mac", "must be a vnc:// address"),
            ("http://host", "must start with vnc://"),
            ("vnc://me:hunter2@host", "Remove the user name and password"),
            ("vnc://me@host", "Remove the user name and password"),
            ("vnc://host/path", "only vnc://host or vnc://host:port"),
            ("vnc://host?token=x", "only vnc://host or vnc://host:port"),
            ("vnc://host#frag", "only vnc://host or vnc://host:port"),
            ("vnc://", "needs a host"),
        ] {
            let error = parse_url(bad).unwrap_err();
            assert!(error.contains(expected), "{bad}: {error}");
            assert!(!error.contains("hunter2"), "{error}");
        }
    }

    #[test]
    fn tailscale_ranges_match_the_engine() {
        assert!(is_tailscale(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1))));
        assert!(is_tailscale(IpAddr::V4(Ipv4Addr::new(100, 127, 255, 254))));
        assert!(!is_tailscale(IpAddr::V4(Ipv4Addr::new(100, 63, 255, 255))));
        assert!(!is_tailscale(IpAddr::V4(Ipv4Addr::new(100, 128, 0, 0))));
        assert!(!is_tailscale(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 2))));
        assert!(!is_tailscale(IpAddr::V4(Ipv4Addr::LOCALHOST)));
        assert!(is_tailscale("fd7a:115c:a1e0::1".parse().unwrap()));
        assert!(!is_tailscale("fd7a:115c:a1e1::1".parse().unwrap()));
        assert!(!is_tailscale(IpAddr::V6(Ipv6Addr::LOCALHOST)));
        assert!(is_tailscale("::ffff:100.100.1.1".parse().unwrap()));
    }

    #[test]
    fn every_resolved_address_must_be_on_the_tailnet() {
        let inside = IpAddr::V4(Ipv4Addr::new(100, 100, 1, 1));
        let outside = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 2));
        assert_eq!(classify(vec![inside]), Route::Tailnet(vec![inside]));
        assert_eq!(
            classify(vec![inside, outside]),
            Route::OffTailnet(vec![outside])
        );
        assert_eq!(classify(Vec::new()), Route::Unresolved);
        // Address literals resolve without DNS.
        assert!(check_route("100.100.1.1", 5900).passes());
        assert_eq!(
            check_route("127.0.0.1", 5900),
            Route::OffTailnet(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)])
        );
        assert!(check_route("fd7a:115c:a1e0::5", 5900).passes());
    }

    #[test]
    fn set_show_and_clear_on_a_temporary_home() {
        let dir = home();
        let home = dir.path();
        let keychain = MemoryKeychain::default();
        let shown = show_at(home, &keychain, &tailnet, "sage").unwrap();
        assert_eq!(shown.screen, None);
        assert!(render_show(&shown).starts_with("No remote screen is set for sage."));

        let outcome = set_at(
            home,
            &keychain,
            "sage",
            "vnc://studio-mac.example.ts.net",
            " owner ",
            secret(),
        )
        .unwrap();
        assert_eq!(
            outcome.keychain_service,
            "ai.opencoven.coven.remote-screen.sage"
        );
        assert_eq!(outcome.port, 5900);
        assert_eq!(
            keychain
                .get("ai.opencoven.coven.remote-screen.sage", "owner")
                .as_deref(),
            Some(secret())
        );
        let text = file_text(home);
        assert!(!text.contains(secret()), "{text}");
        assert!(text.contains("version = 1"), "{text}");
        assert!(text.contains("[familiars.sage]"), "{text}");
        assert!(text.contains("user = \"owner\""), "{text}");
        let rendered = render_set("sage", "owner", &outcome);
        assert!(!rendered.contains(secret()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(config_path(home))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        let shown = show_at(home, &keychain, &tailnet, "sage").unwrap();
        let screen = shown.screen.as_ref().unwrap();
        assert_eq!(screen.password_state, PasswordState::Stored);
        assert_eq!(screen.host.as_deref(), Some("studio-mac.example.ts.net"));
        let rendered = render_show(&shown);
        assert!(!rendered.contains(secret()), "{rendered}");
        assert!(rendered.contains("stored in the keychain"), "{rendered}");
        assert!(rendered.contains("on your tailnet"), "{rendered}");
        assert!(rendered.contains("did not connect"), "{rendered}");
        let json = shown_json(&shown);
        assert_eq!(json["passwordStored"], true);
        assert_eq!(json["route"]["status"], "tailnet");
        assert!(!json.to_string().contains(secret()));

        // Another familiar is unaffected.
        assert_eq!(
            show_at(home, &keychain, &tailnet, "nova").unwrap().screen,
            None
        );

        assert_eq!(
            clear_at(home, &keychain, "sage").unwrap(),
            Cleared::Removed {
                keychain_item: true
            }
        );
        assert_eq!(keychain.len(), 0);
        assert_eq!(
            show_at(home, &keychain, &tailnet, "sage").unwrap().screen,
            None
        );
        assert_eq!(clear_at(home, &keychain, "sage").unwrap(), Cleared::NotSet);
    }

    #[test]
    fn setting_a_new_account_removes_the_old_password() {
        let dir = home();
        let keychain = MemoryKeychain::default();
        set_at(
            dir.path(),
            &keychain,
            "sage",
            "vnc://100.100.1.1",
            "old",
            secret(),
        )
        .unwrap();
        set_at(
            dir.path(),
            &keychain,
            "sage",
            "vnc://100.100.1.1",
            "new",
            other_secret(),
        )
        .unwrap();
        let service = keychain_service("sage");
        assert_eq!(keychain.get(&service, "old"), None);
        assert_eq!(
            keychain.get(&service, "new").as_deref(),
            Some(other_secret())
        );
    }

    #[test]
    fn set_refuses_unknown_familiars_and_bad_input_without_changing_anything() {
        let dir = home();
        let home = dir.path();
        let keychain = MemoryKeychain::default();
        let unknown = set_at(
            home,
            &keychain,
            "ghost",
            "vnc://100.100.1.1",
            "owner",
            secret(),
        )
        .unwrap_err();
        let message = format!("{unknown:#}");
        assert!(message.contains("unknown familiar `ghost`"), "{message}");
        assert!(message.contains("Nothing was changed"), "{message}");
        let bad_url = set_at(
            home,
            &keychain,
            "sage",
            "vnc://owner:pw@host",
            "owner",
            secret(),
        )
        .unwrap_err()
        .to_string();
        assert!(
            bad_url.contains("Remove the user name and password"),
            "{bad_url}"
        );
        let empty_user = set_at(home, &keychain, "sage", "vnc://host", "  ", secret()).unwrap_err();
        assert!(
            empty_user.to_string().contains("account name"),
            "{empty_user}"
        );
        let empty_password = set_at(
            home,
            &keychain,
            "sage",
            "vnc://host",
            "owner",
            &secret()[..0],
        )
        .unwrap_err();
        assert!(empty_password.to_string().contains("must not be empty"));

        keychain.refuse.set(true);
        let refused = set_at(home, &keychain, "sage", "vnc://host", "owner", secret()).unwrap_err();
        assert!(format!("{refused:#}").contains("Nothing was changed"));
        assert_eq!(keychain.len(), 0);
        assert!(!config_path(home).exists());
    }

    #[test]
    fn a_keychain_refusal_keeps_the_screen_on_clear() {
        let dir = home();
        let keychain = MemoryKeychain::default();
        set_at(
            dir.path(),
            &keychain,
            "sage",
            "vnc://host",
            "owner",
            secret(),
        )
        .unwrap();
        keychain.refuse.set(true);
        let error = clear_at(dir.path(), &keychain, "sage").unwrap_err();
        assert!(
            format!("{error:#}").contains("Nothing was changed"),
            "{error:#}"
        );
        assert!(load(dir.path()).unwrap().contains_key("sage"));
    }

    #[test]
    fn a_keychain_refusal_puts_the_previous_screen_back_on_set() {
        let dir = home();
        let keychain = MemoryKeychain::default();
        set_at(
            dir.path(),
            &keychain,
            "sage",
            "vnc://host",
            "owner",
            secret(),
        )
        .unwrap();
        let before = load(dir.path()).unwrap();

        keychain.refuse.set(true);
        let error = set_at(
            dir.path(),
            &keychain,
            "sage",
            "vnc://other-host",
            "someone",
            other_secret(),
        )
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("Nothing was changed"),
            "{error:#}"
        );
        keychain.refuse.set(false);
        assert_eq!(load(dir.path()).unwrap(), before);
        assert_eq!(keychain.len(), 1);
        assert_eq!(
            keychain.get(&keychain_service("sage"), "owner").as_deref(),
            Some(secret())
        );
    }

    /// A file that cannot be written leaves the keychain as it was: no new
    /// password that no screen names, and no screen whose password is gone.
    #[cfg(unix)]
    #[test]
    fn a_failed_file_write_leaves_the_keychain_untouched() {
        use std::os::unix::fs::PermissionsExt;
        let dir = home();
        let keychain = MemoryKeychain::default();
        set_at(
            dir.path(),
            &keychain,
            "sage",
            "vnc://host",
            "owner",
            secret(),
        )
        .unwrap();
        let before = load(dir.path()).unwrap();
        let mode = std::fs::metadata(dir.path()).unwrap().permissions().mode();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o500)).unwrap();
        // A superuser writes anyway; the check below only means something
        // when the directory really refuses a new file.
        let writable = tempfile::tempfile_in(dir.path()).is_ok();

        let set = set_at(
            dir.path(),
            &keychain,
            "sage",
            "vnc://other-host",
            "someone",
            other_secret(),
        );
        let cleared = clear_at(dir.path(), &keychain, "sage");
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(mode)).unwrap();
        if writable {
            return;
        }

        let set = set.unwrap_err();
        assert!(
            format!("{set:#}").contains("Nothing was changed"),
            "{set:#}"
        );
        let cleared = cleared.unwrap_err();
        assert!(
            format!("{cleared:#}").contains("Nothing was changed"),
            "{cleared:#}"
        );
        assert_eq!(load(dir.path()).unwrap(), before);
        assert_eq!(keychain.len(), 1);
        assert_eq!(
            keychain.get(&keychain_service("sage"), "owner").as_deref(),
            Some(secret())
        );
    }

    #[test]
    fn show_reports_a_missing_password_and_an_off_tailnet_host() {
        let dir = home();
        let keychain = MemoryKeychain::default();
        set_at(
            dir.path(),
            &keychain,
            "sage",
            "vnc://127.0.0.1",
            "owner",
            secret(),
        )
        .unwrap();
        keychain.remove(&keychain_service("sage"), "owner").unwrap();
        let shown = show_at(dir.path(), &keychain, &check_route, "sage").unwrap();
        let screen = shown.screen.as_ref().unwrap();
        assert_eq!(screen.password_state, PasswordState::Missing);
        assert!(!screen.route.as_ref().unwrap().passes());
        let rendered = render_show(&shown);
        assert!(rendered.contains("not in the keychain"), "{rendered}");
        assert!(rendered.contains("not on your tailnet"), "{rendered}");

        let doctor = doctor_at(dir.path(), &keychain, &check_route).unwrap();
        assert_eq!(doctor.len(), 1);
        let (passes, message, hint) = doctor[0].check();
        assert!(!passes);
        assert_eq!(
            message,
            "remote screen set, but its host is not on your tailnet and its keychain password is missing"
        );
        assert!(!message.contains("127.0.0.1"));
        assert!(hint.unwrap().contains("coven familiar screen set sage"));
    }

    #[test]
    fn launches_get_the_screen_only_for_the_engine_and_a_configured_familiar() {
        let dir = home();
        let keychain = MemoryKeychain::default();
        assert_eq!(for_launch(dir.path(), Some("sage")).unwrap(), None);
        set_at(
            dir.path(),
            &keychain,
            "sage",
            "vnc://100.100.1.1:5901",
            "owner",
            secret(),
        )
        .unwrap();
        let screen = for_launch(dir.path(), Some("sage")).unwrap().unwrap();
        assert_eq!(
            screen,
            LaunchScreen {
                url: "vnc://100.100.1.1:5901".into(),
                user: "owner".into(),
                keychain_service: "ai.opencoven.coven.remote-screen.sage".into(),
            }
        );
        assert_eq!(for_launch(dir.path(), Some("nova")).unwrap(), None);
        assert_eq!(for_launch(dir.path(), None).unwrap(), None);

        let set = engine_environment(engine::ENGINE_HARNESS_ID, Some(&screen));
        assert_eq!(
            set,
            vec![
                (
                    URL_ENV.to_owned(),
                    Some("vnc://100.100.1.1:5901".to_owned())
                ),
                (USER_ENV.to_owned(), Some("owner".to_owned())),
                (
                    KEYCHAIN_SERVICE_ENV.to_owned(),
                    Some("ai.opencoven.coven.remote-screen.sage".to_owned())
                ),
            ]
        );
        assert!(!format!("{set:?}").contains(secret()));
        assert_eq!(
            engine_environment(engine::ENGINE_HARNESS_ID, None),
            ENV_NAMES
                .iter()
                .map(|name| ((*name).to_owned(), None))
                .collect::<Vec<_>>()
        );
        for harness in ["codex", "claude", "copilot"] {
            assert!(engine_environment(harness, Some(&screen)).is_empty());
        }
    }

    #[test]
    fn an_invalid_file_or_entry_refuses_the_launch() {
        let dir = home();
        std::fs::write(
            config_path(dir.path()),
            "version = 1\n[familiars.sage]\nurl = 3\n",
        )
        .unwrap();
        let error = for_launch(dir.path(), Some("sage"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("not a valid remote screen file"), "{error}");
        std::fs::write(
            config_path(dir.path()),
            "version = 1\n[familiars.sage]\nurl = \"vnc://host/x\"\nuser = \"owner\"\n",
        )
        .unwrap();
        let error = for_launch(dir.path(), Some("sage"))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("coven familiar screen clear sage"),
            "{error}"
        );
        std::fs::write(config_path(dir.path()), "version = 2\n").unwrap();
        let error = for_launch(dir.path(), Some("sage"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("Update Coven"), "{error}");
    }

    #[test]
    fn stdin_passwords_drop_one_line_break() {
        let read = |bytes: &[u8]| password_from_stdin(&mut &bytes[..]).map(|p| p.to_string());
        assert_eq!(read(b"secret\n").unwrap(), "secret");
        assert_eq!(read(b"secret\r\n").unwrap(), "secret");
        assert_eq!(read(b"secret").unwrap(), "secret");
        assert_eq!(read(b" two words \n\n").unwrap(), " two words \n");
        assert!(read(b"\n")
            .unwrap_err()
            .to_string()
            .contains("No password arrived"));
        assert!(read(&[0xff, 0xfe])
            .unwrap_err()
            .to_string()
            .contains("not UTF-8"));
        assert!(read(&vec![b'a'; MAX_PASSWORD_BYTES + 1])
            .unwrap_err()
            .to_string()
            .contains("longer than"));
    }
}
