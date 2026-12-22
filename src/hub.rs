//! The idler engine: every Steam account, its connection, sign-in, game idling, the trading
//! card farm and key redemption.
//!
//! All state lives in one `HubState` behind a std mutex. Background tasks never hold the lock
//! across an await: they lock, read or change what they need, and unlock. Each task carries a
//! generation number (connection, run, timer) and does nothing if that number is out of date.

use crate::config::{self, AccountRecord};
use crate::web;
use futures_util::StreamExt;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use steam_vent::auth::GuardTokenType;
use steam_vent::connection::UnAuthenticatedConnection;
use steam_vent::{
    Connection, ConnectionError, ConnectionTrait, EResult, LoginError, LogonOptions, NetworkError,
    PollStatus, ServerList,
};
use steam_vent_proto_steam::enums_clientserver::EMsg;
use steam_vent_proto_steam::steammessages_auth_steamclient::{
    CAuthentication_AccessToken_GenerateForApp_Request, ETokenRenewalType,
};
use steam_vent_proto_steam::steammessages_clientserver::{
    CMsgClientGamesPlayed, cmsg_client_games_played::GamePlayed,
};
use steam_vent_proto_steam::steammessages_clientserver_2::{
    CMsgClientPlayingSessionState, CMsgClientPurchaseResponse, CMsgClientRegisterKey,
};
use steam_vent_proto_steam::steammessages_clientserver_friends::CMsgClientChangeStatus;
use steam_vent_proto_steam::steammessages_clientserver_login::CMsgClientLoggedOff;
use steam_vent_proto_steam::steammessages_storebrowse_steamclient::{
    CStoreBrowse_GetItems_Request, StoreBrowseContext, StoreBrowseItemDataRequest, StoreItemID,
};
use tauri::async_runtime::spawn;
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

/// Steam caps how many games one account can be "in" at the same time.
pub const MAX_APPS: usize = 33;
/// How long games stay closed during a refresh before being reopened.
const RESTART_PAUSE: Duration = Duration::from_secs(3);
/// After you quit a game, wait this long before idling again, so restarting it or switching
/// to another game isn't interrupted.
const RESUME_DELAY: Duration = Duration::from_secs(30);
/// After a reconnect, give Steam a moment to report a game in progress before idling again.
const RECONNECT_SETTLE: Duration = Duration::from_secs(5);
const MAX_LOGS: usize = 200;
const SNAPSHOT_LOGS: usize = 80;
/// Pause between key redemptions, to stay clear of Steam's rate limit.
const REDEEM_GAP: Duration = Duration::from_millis(2500);
const MAX_KEYS: usize = 50;
/// A QR code stays valid this long; it is renewed automatically a few times before asking.
const QR_LIFETIME: Duration = Duration::from_secs(120);
const QR_AUTO_RENEWS: u32 = 5;
const MACHINE_NAME: &str = "Steam Idler";
const WINDOWS_10: u32 = 16;
const LOGIN_TIMEOUT: Duration = Duration::from_secs(45);

/// Online status options (values match Steam's EPersonaState), in menu order.
pub const PERSONAS: [(u8, &str); 8] = [
    (1, "Online"),
    (3, "Away"),
    (2, "Busy"),
    (4, "Snooze"),
    (6, "Looking to Play"),
    (5, "Looking to Trade"),
    (7, "Invisible"),
    (0, "Offline"),
];

fn persona_name(p: u8) -> &'static str {
    PERSONAS.iter().find(|(v, _)| *v == p).map(|(_, n)| *n).unwrap_or("Online")
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn plural(n: usize, word: &str) -> String {
    format!("{n} {word}{}", if n == 1 { "" } else { "s" })
}

fn mask_key(k: &str) -> String {
    k.split('-')
        .enumerate()
        .map(|(i, p)| if i == 0 { p.to_string() } else { "•".repeat(p.len()) })
        .collect::<Vec<_>>()
        .join("-")
}

fn is_steam_key(k: &str) -> bool {
    let parts: Vec<&str> = k.split('-').collect();
    (3..=6).contains(&parts.len())
        && parts.iter().all(|p| (4..=6).contains(&p.len()) && p.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()))
}

// ------------------------------------------------------------------ errors

/// EResult codes that do NOT mean the saved login token is bad.
fn transient(code: i32) -> bool {
    // Fail, NoConnection, LoggedInElsewhere, Busy, Timeout, ServiceUnavailable,
    // LogonSessionReplaced, TryAnotherCM, RateLimitExceeded
    matches!(code, 2 | 3 | 6 | 10 | 16 | 20 | 34 | 48 | 84)
}

/// What went wrong while signing in, reduced to what the app needs to decide.
struct LoginFail {
    message: String,
    /// The saved token is fine; try again later.
    retry: bool,
    /// The saved token was rejected.
    bad_token: bool,
}

fn describe_login_error(e: &ConnectionError, using_token: bool) -> LoginFail {
    let code = match e {
        ConnectionError::LoginError(LoginError::Unknown(r)) => Some(*r as i32),
        ConnectionError::Network(NetworkError::ApiError(r)) => Some(*r as i32),
        _ => None,
    };
    let net = |msg: String| LoginFail { message: msg, retry: true, bad_token: false };
    match e {
        ConnectionError::Network(NetworkError::ApiError(_)) | ConnectionError::LoginError(LoginError::Unknown(_)) => {
            let c = code.unwrap_or(2);
            if c == 6 || c == 34 {
                LoginFail { message: "This Steam session was replaced by another sign-in.".into(), retry: true, bad_token: false }
            } else if transient(c) {
                net(format!("Steam is busy right now (code {c})."))
            } else if using_token {
                LoginFail { message: "Your saved sign-in expired. Please sign in again.".into(), retry: false, bad_token: true }
            } else if c == 9 {
                LoginFail { message: "The sign-in was denied on your phone.".into(), retry: false, bad_token: false }
            } else if c == 27 {
                LoginFail { message: "The sign-in request expired. Please try again.".into(), retry: false, bad_token: false }
            } else if c == 65 || c == 88 {
                LoginFail { message: "That Steam Guard code was not accepted.".into(), retry: false, bad_token: false }
            } else {
                LoginFail { message: format!("Steam refused the sign-in (code {c})."), retry: false, bad_token: false }
            }
        }
        ConnectionError::Network(e) => net(format!("Couldn't reach Steam ({e}).")),
        ConnectionError::LoginError(LoginError::RateLimited) => LoginFail {
            message: "Steam is rate limiting sign-ins. Wait a few minutes and try again.".into(),
            retry: using_token,
            bad_token: false,
        },
        ConnectionError::LoginError(LoginError::InvalidCredentials) if !using_token => {
            LoginFail { message: "Wrong account name or password.".into(), retry: false, bad_token: false }
        }
        ConnectionError::LoginError(LoginError::UnavailableAccount) => {
            LoginFail { message: "This Steam account is not available.".into(), retry: false, bad_token: using_token }
        }
        _ if using_token => LoginFail { message: "Your saved sign-in expired. Please sign in again.".into(), retry: false, bad_token: true },
        ConnectionError::Aborted => LoginFail { message: "Sign-in cancelled.".into(), retry: false, bad_token: false },
        other => LoginFail { message: format!("Sign-in failed: {other}"), retry: false, bad_token: false },
    }
}

// --------------------------------------------------------------- server list

static SERVERS: tokio::sync::Mutex<Option<ServerList>> = tokio::sync::Mutex::const_new(None);

async fn server_list() -> Result<ServerList, ConnectionError> {
    let mut guard = SERVERS.lock().await;
    if let Some(list) = guard.as_ref() {
        return Ok(list.clone());
    }
    let list = ServerList::discover().await.map_err(|e| {
        ConnectionError::Network(NetworkError::IO(std::io::Error::other(e.to_string())))
    })?;
    *guard = Some(list.clone());
    Ok(list)
}

async fn forget_servers() {
    *SERVERS.lock().await = None;
}

// -------------------------------------------------------------------- state

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct Guard {
    #[serde(rename = "type")]
    kind: &'static str,
    domain: Option<String>,
    last_code_wrong: bool,
    /// Steam wants a typed code (otherwise approving in the app is the only way).
    code: bool,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct Qr {
    svg: Option<String>,
    scanned: bool,
    expired: bool,
    expires_at: Option<u64>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct Auth {
    status: &'static str, // loggedOut | loggingIn | guard | qr | loggedIn | reconnecting
    guard: Option<Guard>,
    error: Option<String>,
    name: String,
    steam_id: String,
    avatar: String,
    qr: Option<Qr>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct Game {
    appid: u32,
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    drops: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hours: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    started_at: Option<u64>,
}

#[derive(Serialize, Clone)]
struct Log {
    id: u64,
    t: u64,
    level: &'static str,
    msg: String,
}

#[derive(Serialize, Clone)]
struct RedeemResult {
    key: String,
    status: &'static str, // pending | working | ok | fail | skipped
    message: String,
    items: Vec<String>,
}

struct Redeem {
    running: bool,
    tag: u64,
    results: Vec<RedeemResult>,
}

struct Account {
    cfg: AccountRecord,
    auth: Auth,
    conn: Option<Connection>,
    conn_gen: u64,
    login_gen: u64,
    connecting: bool,
    using_token: bool,
    disposed: bool,
    logged_off_reason: Option<i32>,
    reconnect_tries: u32,
    guard_tx: Option<mpsc::UnboundedSender<String>>,
    flow_cancel: Option<CancellationToken>,

    running: bool,
    paused: bool,
    blocked: bool,
    /// When idling comes back after your own game ended (only while paused).
    resume_at: Option<u64>,
    resume_gen: u64,
    scanning: bool,
    restarting: bool,
    active: Vec<Game>,
    farm_games: Vec<web::BadgeGame>,
    names: HashMap<u32, String>,
    logs: VecDeque<Log>,
    log_seq: u64,
    run_id: u64,
    refresh_gen: u64,
    check_gen: u64,
    relogin_gen: u64,
    started_at: Option<u64>,
    next_refresh_at: Option<u64>,
    next_check_at: Option<u64>,
    last_check_at: Option<u64>,
    cards_dropped: u32,
    cookies: Option<String>,
    redeem: Option<Redeem>,
    redeem_gen: u64,
}

impl Account {
    fn new(cfg: AccountRecord) -> Self {
        Account {
            cfg,
            auth: Auth {
                status: "loggedOut",
                guard: None,
                error: None,
                name: String::new(),
                steam_id: String::new(),
                avatar: String::new(),
                qr: None,
            },
            conn: None,
            conn_gen: 0,
            login_gen: 0,
            connecting: false,
            using_token: false,
            disposed: false,
            logged_off_reason: None,
            reconnect_tries: 0,
            guard_tx: None,
            flow_cancel: None,
            running: false,
            paused: false,
            blocked: false,
            resume_at: None,
            resume_gen: 0,
            scanning: false,
            restarting: false,
            active: Vec::new(),
            farm_games: Vec::new(),
            names: HashMap::new(),
            logs: VecDeque::new(),
            log_seq: 0,
            run_id: 0,
            refresh_gen: 0,
            check_gen: 0,
            relogin_gen: 0,
            started_at: None,
            next_refresh_at: None,
            next_check_at: None,
            last_check_at: None,
            cards_dropped: 0,
            cookies: None,
            redeem: None,
            redeem_gen: 0,
        }
    }

    fn logged_in(&self) -> bool {
        self.auth.status == "loggedIn" && self.conn.is_some()
    }

    fn who(&self) -> String {
        if !self.auth.name.is_empty() {
            self.auth.name.clone()
        } else if !self.cfg.account_name.is_empty() {
            self.cfg.account_name.clone()
        } else {
            "new account".into()
        }
    }

    fn log(&mut self, level: &'static str, msg: impl Into<String>) {
        let msg = msg.into();
        self.log_seq += 1;
        eprintln!("{:<7} [{}] {msg}", level.to_uppercase(), self.who());
        self.logs.push_back(Log { id: self.log_seq, t: now_ms(), level, msg });
        while self.logs.len() > MAX_LOGS {
            self.logs.pop_front();
        }
    }

    fn name_of(&self, appid: u32) -> String {
        self.names.get(&appid).cloned().unwrap_or_else(|| format!("App {appid}"))
    }

    fn cancel_flow(&mut self) {
        if let Some(t) = self.flow_cancel.take() {
            t.cancel();
        }
        self.guard_tx = None;
    }

    /// Sends the current game list to Steam (or nothing, when paused or stopped).
    fn apply_playing(&self) {
        if !self.logged_in() || !self.running || self.paused {
            return;
        }
        let ids: Vec<u32> = self.active.iter().map(|g| g.appid).collect();
        send_games(self.conn.clone(), ids);
    }

    fn apply_persona(&self) {
        let Some(conn) = self.conn.clone() else { return };
        let state = self.cfg.persona as u32;
        spawn(async move {
            let msg = CMsgClientChangeStatus {
                persona_state: Some(state),
                persona_set_by_user: Some(true),
                ..Default::default()
            };
            let _ = conn.send(msg).await;
        });
    }

    /// Stops idling. Returns true if it was running.
    fn stop(&mut self, silent: bool) -> bool {
        self.run_id += 1;
        self.refresh_gen += 1;
        self.check_gen += 1;
        let was = self.running;
        self.running = false;
        self.paused = false;
        self.resume_at = None;
        self.resume_gen += 1;
        self.scanning = false;
        self.restarting = false;
        self.active.clear();
        self.next_refresh_at = None;
        self.next_check_at = None;
        if self.logged_in() {
            send_games(self.conn.clone(), Vec::new());
        }
        if was && !silent {
            self.log("info", "Stopped. All games closed.");
        }
        was
    }

    /// Closes everything and signs this session out for good.
    fn dispose(&mut self) {
        self.cancel_flow();
        self.stop(true);
        self.disposed = true;
        self.relogin_gen += 1;
        self.login_gen += 1;
        self.redeem_gen += 1;
        if let Some(r) = &mut self.redeem {
            r.running = false;
        }
        if let Some(conn) = self.conn.take() {
            spawn(async move { conn.close().await });
        }
    }

    /// Picks the games to farm right now. Returns true if the set changed.
    fn fill_active(&mut self) -> bool {
        let order = self.cfg.settings.sort_order.clone();
        let mut sorted = self.farm_games.clone();
        sorted.sort_by(|a, b| {
            use std::cmp::Ordering;
            let hours = |a: &web::BadgeGame, b: &web::BadgeGame| b.hours.partial_cmp(&a.hours).unwrap_or(Ordering::Equal);
            match order.as_str() {
                "fewest" => a.drops.cmp(&b.drops).then_with(|| hours(a, b)),
                "playtime" => hours(a, b).then_with(|| b.drops.cmp(&a.drops)),
                _ => b.drops.cmp(&a.drops).then_with(|| hours(a, b)),
            }
        });
        sorted.truncate(MAX_APPS);
        let prev: HashMap<u32, Option<u64>> = self.active.iter().map(|g| (g.appid, g.started_at)).collect();
        let mut before: Vec<u32> = self.active.iter().map(|g| g.appid).collect();
        before.sort_unstable();
        let now = now_ms();
        self.active = sorted
            .iter()
            .map(|g| Game {
                appid: g.appid,
                name: g.name.clone(),
                drops: Some(g.drops),
                hours: Some(g.hours),
                started_at: prev.get(&g.appid).copied().flatten().or(Some(now)),
            })
            .collect();
        let mut after: Vec<u32> = self.active.iter().map(|g| g.appid).collect();
        after.sort_unstable();
        before != after
    }

    fn snapshot(&self) -> Value {
        let farm = self.cfg.mode == "farm";
        let active_ids: Vec<u32> = self.active.iter().map(|g| g.appid).collect();
        let queue: Vec<Value> = if farm {
            self.farm_games
                .iter()
                .filter(|g| !active_ids.contains(&g.appid))
                .map(|g| json!({ "appid": g.appid, "name": g.name, "drops": g.drops, "hours": g.hours }))
                .collect()
        } else {
            Vec::new()
        };
        let mut auth = serde_json::to_value(&self.auth).unwrap_or(Value::Null);
        auth["accountName"] = json!(self.cfg.account_name);
        auth["hasToken"] = json!(!self.cfg.refresh_token.is_empty());
        let logs: Vec<&Log> = self.logs.iter().skip(self.logs.len().saturating_sub(SNAPSHOT_LOGS)).collect();
        json!({
            "id": self.cfg.id,
            "auth": auth,
            "persona": self.cfg.persona,
            "redeem": self.redeem.as_ref().map(|r| json!({ "running": r.running, "results": r.results })),
            "mode": self.cfg.mode,
            "running": self.running,
            "paused": self.paused,
            "resumeAt": self.resume_at,
            "scanning": self.scanning,
            "restarting": self.restarting,
            "settings": self.cfg.settings,
            "idleApps": self.cfg.idle_apps.iter().map(|id| json!({ "appid": id, "name": self.names.get(id) })).collect::<Vec<_>>(),
            "active": self.active,
            "queue": queue,
            "totals": {
                "drops": self.farm_games.iter().map(|g| g.drops).sum::<u32>(),
                "games": self.farm_games.len(),
                "dropped": self.cards_dropped,
            },
            "startedAt": self.started_at,
            "nextRefreshAt": self.next_refresh_at,
            "nextCheckAt": self.next_check_at,
            "lastCheckAt": self.last_check_at,
            "logs": logs,
        })
    }
}

fn send_games(conn: Option<Connection>, ids: Vec<u32>) {
    let Some(conn) = conn else { return };
    spawn(async move {
        let _ = conn.send_with_kind(games_msg(&ids), EMsg::k_EMsgClientGamesPlayedWithDataBlob).await;
    });
}

fn games_msg(ids: &[u32]) -> CMsgClientGamesPlayed {
    CMsgClientGamesPlayed {
        games_played: ids
            .iter()
            .map(|id| GamePlayed { game_id: Some(*id as u64), ..Default::default() })
            .collect(),
        client_os_type: Some(WINDOWS_10),
        ..Default::default()
    }
}

struct HubState {
    accounts: Vec<Account>,
    pending: Option<Account>,
    last_added: (Option<String>, u64),
}

impl HubState {
    fn get(&mut self, id: &str) -> Option<&mut Account> {
        if let Some(p) = self.pending.as_mut().filter(|p| p.cfg.id == id) {
            return Some(p);
        }
        self.accounts.iter_mut().find(|a| a.cfg.id == id)
    }

    fn save(&self) {
        config::save(&config::Config { accounts: self.accounts.iter().map(|a| a.cfg.clone()).collect() });
    }
}

type Res<T = ()> = Result<T, String>;

pub struct Hub {
    state: Mutex<HubState>,
    changed: tokio::sync::Notify,
}

impl Hub {
    pub fn new() -> (Arc<Hub>, Option<String>) {
        let (cfg, note) = config::load();
        let mut accounts: Vec<Account> = cfg.accounts.into_iter().map(Account::new).collect();
        if let Some(n) = &note {
            for a in &mut accounts {
                a.log("info", n.clone());
            }
        }
        let hub = Arc::new(Hub {
            state: Mutex::new(HubState { accounts, pending: None, last_added: (None, 0) }),
            changed: tokio::sync::Notify::new(),
        });
        (hub, note)
    }

    fn lock(&self) -> MutexGuard<'_, HubState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn changed(&self) {
        self.changed.notify_one();
    }

    pub async fn wait_changed(&self) {
        self.changed.notified().await;
    }

    /// Runs `f` on one account (saved or pending), then marks the state as changed.
    fn with<R>(&self, id: &str, f: impl FnOnce(&mut Account) -> R) -> Option<R> {
        let r = {
            let mut st = self.lock();
            st.get(id).map(f)
        };
        self.changed();
        r
    }

    fn with_save<R>(&self, id: &str, f: impl FnOnce(&mut Account) -> R) -> Option<R> {
        let r = {
            let mut st = self.lock();
            let r = st.get(id).map(f);
            st.save();
            r
        };
        self.changed();
        r
    }

    fn account(&self, id: &str) -> Res<()> {
        let mut st = self.lock();
        if st.accounts.iter_mut().any(|a| a.cfg.id == id) { Ok(()) } else { Err("That account no longer exists.".into()) }
    }

    pub fn snapshot(&self) -> Value {
        let st = self.lock();
        json!({
            "now": now_ms(),
            "maxApps": MAX_APPS,
            "personaNames": PERSONAS.iter().map(|(v, n)| (v.to_string(), json!(n))).collect::<serde_json::Map<_, _>>(),
            "accounts": st.accounts.iter().map(Account::snapshot).collect::<Vec<_>>(),
            "pending": st.pending.as_ref().map(|p| json!({ "auth": p.snapshot()["auth"] })),
            "lastAdded": { "id": st.last_added.0, "seq": st.last_added.1 },
        })
    }

    /// Short status for the tray icon tooltip.
    pub fn summary(&self) -> (usize, usize) {
        let st = self.lock();
        let running = st.accounts.iter().filter(|a| a.running).count();
        let games = st.accounts.iter().filter(|a| a.running && !a.paused).map(|a| a.active.len()).sum();
        (running, games)
    }

    pub fn any_running(&self) -> bool {
        self.lock().accounts.iter().any(|a| a.running)
    }

    pub fn sign_in_saved(self: &Arc<Self>) {
        let ids: Vec<String> = self.lock().accounts.iter().map(|a| a.cfg.id.clone()).collect();
        for id in ids {
            self.login_with_token(&id);
        }
    }

    // -------------------------------------------------------------- signing in

    /// Signs an account in with its saved refresh token. Returns false if it has none.
    fn login_with_token(self: &Arc<Self>, id: &str) -> bool {
        enum Start {
            NoToken,
            Busy,
            Go(String, String, LogonOptions, u64),
        }
        let start = self
            .with(id, |a| {
                if a.cfg.refresh_token.is_empty() || a.disposed {
                    return Start::NoToken;
                }
                if a.logged_in() || a.connecting {
                    return Start::Busy;
                }
                a.connecting = true;
                a.using_token = true;
                a.login_gen += 1;
                if a.auth.status != "reconnecting" {
                    a.auth.status = "loggingIn";
                    a.log("info", "Signing in with your saved login…");
                }
                a.auth.guard = None;
                let opts = LogonOptions {
                    logon_id: a.cfg.logon_id,
                    machine_name: MACHINE_NAME.into(),
                    client_os_type: WINDOWS_10,
                };
                Start::Go(a.cfg.refresh_token.clone(), a.cfg.account_name.clone(), opts, a.login_gen)
            })
            .unwrap_or(Start::NoToken);
        let (token, name, opts, tag) = match start {
            Start::NoToken => return false,
            Start::Busy => return true,
            Start::Go(t, n, o, g) => (t, n, o, g),
        };
        let hub = self.clone();
        let id = id.to_string();
        spawn(async move {
            let res = timeout(LOGIN_TIMEOUT, async {
                let list = server_list().await?;
                Connection::access_with(&list, &name, &token, &opts).await
            })
            .await;
            let still = hub.with(&id, |a| a.login_gen == tag && !a.disposed).unwrap_or(false);
            match res {
                Ok(Ok(conn)) if still => hub.on_logged_on(&id, conn),
                Ok(Ok(conn)) => conn.close().await,
                _ if !still => {}
                Ok(Err(e)) => {
                    if matches!(e, ConnectionError::Network(_)) {
                        forget_servers().await;
                    }
                    let fail = describe_login_error(&e, true);
                    hub.on_login_failed(&id, fail);
                }
                Err(_) => {
                    forget_servers().await;
                    hub.on_login_failed(&id, LoginFail { message: "Steam took too long to answer.".into(), retry: true, bad_token: false });
                }
            }
        });
        true
    }

    fn on_login_failed(self: &Arc<Self>, id: &str, fail: LoginFail) {
        let retry_in = self.with_save(id, |a| {
            a.connecting = false;
            a.guard_tx = None;
            a.auth.guard = None;
            a.auth.qr = None;
            a.cookies = None;
            if fail.bad_token {
                a.cfg.refresh_token.clear();
            }
            if fail.retry && !a.cfg.refresh_token.is_empty() {
                a.reconnect_tries += 1;
                let secs = [10u64, 30, 60, 120, 300][(a.reconnect_tries as usize - 1).min(4)];
                a.auth.status = "reconnecting";
                a.auth.error = Some(fail.message.clone());
                a.log("warn", format!("{} Retrying in {secs}s.", fail.message));
                Some(Duration::from_secs(secs))
            } else {
                a.stop(true);
                a.auth.status = "loggedOut";
                a.auth.error = Some(fail.message.clone());
                a.log("error", fail.message.clone());
                None
            }
        });
        if let Some(Some(delay)) = retry_in {
            self.schedule_relogin(id, delay);
        }
    }

    fn schedule_relogin(self: &Arc<Self>, id: &str, delay: Duration) {
        let Some(tag) = self.with(id, |a| {
            a.relogin_gen += 1;
            a.relogin_gen
        }) else {
            return;
        };
        let hub = self.clone();
        let id = id.to_string();
        spawn(async move {
            sleep(delay).await;
            let due = hub.with(&id, |a| a.relogin_gen == tag && !a.disposed && a.auth.status == "reconnecting").unwrap_or(false);
            if due {
                hub.login_with_token(&id);
            }
        });
    }

    /// Steam accepted the sign-in.
    fn on_logged_on(self: &Arc<Self>, id: &str, conn: Connection) {
        let steam_id = u64::from(conn.steam_id()).to_string();
        let tag = self.with_save(id, |a| {
            if let Some(old) = a.conn.take() {
                spawn(async move { old.close().await });
            }
            let reconnect = a.auth.status == "reconnecting";
            a.conn = Some(conn.clone());
            a.conn_gen += 1;
            a.connecting = false;
            a.reconnect_tries = 0;
            a.relogin_gen += 1;
            a.logged_off_reason = None;
            a.cookies = None;
            a.guard_tx = None;
            a.flow_cancel = None;
            a.auth.status = "loggedIn";
            a.auth.error = None;
            a.auth.guard = None;
            a.auth.qr = None;
            a.auth.steam_id = steam_id.clone();
            a.cfg.steam_id = steam_id.clone();
            let label = if a.cfg.account_name.is_empty() { "your account".to_string() } else { a.cfg.account_name.clone() };
            a.log("success", if reconnect { "Reconnected to Steam.".to_string() } else { format!("Signed in to Steam as {label}.") });
            a.apply_persona();
            a.blocked = false; // Steam reports it again if a game is in progress
            a.conn_gen
        });
        let Some(tag) = tag else {
            spawn(async move { conn.close().await });
            return;
        };
        self.resume_after_logon(id, tag);
        self.watch_connection(id, conn.clone(), tag);
        self.load_profile(id, &steam_id);
        self.renew_token(id, conn);
        let idle = self.with(id, |a| (a.cfg.mode == "idle").then(|| a.cfg.idle_apps.clone())).flatten();
        if let Some(ids) = idle.filter(|v| !v.is_empty()) {
            self.resolve_names(id, ids);
        }
        self.promote_pending(id);
    }

    /// Listens for disconnects, sign-outs and "playing elsewhere" on this connection.
    fn watch_connection(self: &Arc<Self>, id: &str, conn: Connection, tag: u64) {
        let hub = self.clone();
        let id = id.to_string();
        let closed = conn.closed();
        let mut logged_off = conn.on::<CMsgClientLoggedOff>();
        let mut playing = conn.on::<CMsgClientPlayingSessionState>();
        // Steam sends the playing state right after sign-in, possibly before we subscribed.
        for raw in conn.take_unprocessed() {
            if raw.kind == EMsg::k_EMsgClientPlayingSessionState {
                if let Ok(m) = raw.into_message::<CMsgClientPlayingSessionState>() {
                    self.on_playing_state(&id, tag, m.playing_blocked(), m.playing_app());
                }
            }
        }
        drop(conn);
        spawn(async move {
            tokio::pin!(closed);
            loop {
                tokio::select! {
                    biased; // read the sign-out reason before noticing the closed socket
                    Some(msg) = logged_off.next() => {
                        if let Ok(m) = msg {
                            let code = m.eresult();
                            hub.with(&id, |a| if a.conn_gen == tag { a.logged_off_reason = Some(code) });
                        }
                    }
                    Some(msg) = playing.next() => {
                        if let Ok(m) = msg {
                            hub.on_playing_state(&id, tag, m.playing_blocked(), m.playing_app());
                        }
                    }
                    _ = &mut closed => break,
                }
            }
            hub.on_disconnected(&id, tag);
        });
    }

    fn on_disconnected(self: &Arc<Self>, id: &str, tag: u64) {
        let retry = self.with(id, |a| {
            if a.conn_gen != tag || a.conn.is_none() || a.disposed {
                return None;
            }
            a.conn = None;
            a.cookies = None;
            let reason = a.logged_off_reason.take();
            if a.cfg.refresh_token.is_empty() {
                a.stop(true);
                a.auth.status = "loggedOut";
                a.auth.error = Some("Disconnected from Steam.".into());
                a.log("error", "Disconnected from Steam.");
                return None;
            }
            a.auth.status = "reconnecting";
            a.blocked = false;
            a.resume_at = None;
            a.resume_gen += 1;
            match reason {
                // Launching a game on Steam signs out the session that was idling.
                Some(6) if a.running => {
                    a.paused = true;
                    a.auth.error = None;
                    a.log("warn", "You started a game, so Steam signed the idler out. Signing back in in 60s; idling resumes once you're done playing.");
                    Some(Duration::from_secs(60))
                }
                Some(6) | Some(34) => {
                    a.auth.error = Some("This Steam session was replaced by another sign-in.".into());
                    a.log("warn", "This Steam session was replaced by another sign-in. Retrying in 60s.");
                    Some(Duration::from_secs(60))
                }
                Some(code) if !transient(code) && code != 1 => {
                    a.auth.error = Some(format!("Steam signed this account out (code {code})."));
                    a.log("warn", format!("Steam signed this account out (code {code}). Reconnecting…"));
                    Some(Duration::from_secs(5))
                }
                _ => {
                    a.auth.error = None;
                    a.log("warn", "Lost connection to Steam. Reconnecting…");
                    Some(Duration::from_secs(3))
                }
            }
        });
        if let Some(Some(delay)) = retry {
            self.schedule_relogin(id, delay);
        }
    }

    /// Steam tells us whether this account is in a game in another session (your own Steam
    /// client, on this PC or elsewhere).
    fn on_playing_state(self: &Arc<Self>, id: &str, tag: u64, blocked: bool, app: u32) {
        let ended = self.with(id, |a| {
            if a.conn_gen != tag {
                return false;
            }
            a.blocked = blocked;
            if !a.running {
                return false;
            }
            if blocked {
                if !a.paused || a.resume_at.is_some() {
                    let what = a.names.get(&app).cloned().unwrap_or_else(|| "a game".into());
                    a.log("warn", format!("You're playing {what}. Idling is paused and resumes when you're done."));
                }
                a.paused = true;
                a.resume_at = None;
                a.resume_gen += 1; // cancels a pending resume
                return false;
            }
            a.paused && a.resume_at.is_none()
        });
        if ended == Some(true) {
            self.with(id, |a| a.log("info", format!("You stopped playing. Idling resumes in {}s.", RESUME_DELAY.as_secs())));
            self.schedule_resume(id);
        }
    }

    /// Un-pauses after RESUME_DELAY, unless another game starts first.
    fn schedule_resume(self: &Arc<Self>, id: &str) {
        let Some(tag) = self.with(id, |a| {
            a.resume_gen += 1;
            a.resume_at = Some(now_ms() + RESUME_DELAY.as_millis() as u64);
            a.resume_gen
        }) else {
            return;
        };
        let hub = self.clone();
        let id = id.to_string();
        spawn(async move {
            sleep(RESUME_DELAY).await;
            hub.finish_resume(&id, tag);
        });
    }

    fn finish_resume(&self, id: &str, tag: u64) {
        self.with(id, |a| {
            if a.resume_gen != tag || !a.running || !a.paused || a.blocked || a.auth.status != "loggedIn" {
                return;
            }
            a.paused = false;
            a.resume_at = None;
            a.apply_playing();
            a.log("success", "Idling resumed.");
        });
    }

    /// Steam forgets what we were playing after a reconnect. Reopen the games, but never on
    /// top of a game you're playing yourself.
    fn resume_after_logon(self: &Arc<Self>, id: &str, conn_tag: u64) {
        match self.with(id, |a| (a.running, a.paused)) {
            Some((true, true)) => self.schedule_resume(id),
            Some((true, false)) => {
                let hub = self.clone();
                let id = id.to_string();
                spawn(async move {
                    sleep(RECONNECT_SETTLE).await;
                    hub.with(&id, |a| {
                        if a.conn_gen == conn_tag {
                            a.apply_playing(); // does nothing if paused or stopped meanwhile
                        }
                    });
                });
            }
            _ => {}
        }
    }

    fn load_profile(self: &Arc<Self>, id: &str, steam_id: &str) {
        let hub = self.clone();
        let id = id.to_string();
        let steam_id = steam_id.to_string();
        spawn(async move {
            if let Some((name, avatar)) = web::profile(&steam_id).await {
                hub.with(&id, |a| {
                    if !name.is_empty() {
                        a.auth.name = name;
                    }
                    a.auth.avatar = avatar;
                });
            }
        });
    }

    /// Asks Steam for a fresh refresh token when the saved one is getting old.
    fn renew_token(self: &Arc<Self>, id: &str, conn: Connection) {
        let hub = self.clone();
        let id = id.to_string();
        spawn(async move {
            let Some(token) = hub.with(&id, |a| a.cfg.refresh_token.clone()) else { return };
            let req = CAuthentication_AccessToken_GenerateForApp_Request {
                refresh_token: Some(token.clone()),
                steamid: Some(u64::from(conn.steam_id())),
                renewal_type: Some(ETokenRenewalType::k_ETokenRenewalType_Allow.into()),
                ..Default::default()
            };
            if let Ok(Ok(res)) = timeout(Duration::from_secs(20), conn.service_method(req)).await {
                let fresh = res.refresh_token().to_string();
                if !fresh.is_empty() && fresh != token {
                    hub.with_save(&id, |a| a.cfg.refresh_token = fresh);
                }
            }
        });
    }

    /// The pending sign-in finished: it becomes a new account, or replaces the existing entry
    /// for the same Steam account (keeping that entry's settings).
    fn promote_pending(self: &Arc<Self>, id: &str) {
        {
            let mut st = self.lock();
            if st.pending.as_ref().map(|p| p.cfg.id.as_str()) != Some(id) {
                return;
            }
            let mut acct = st.pending.take().expect("pending");
            let steam_id = acct.cfg.steam_id.clone();
            let name = acct.cfg.account_name.to_lowercase();
            let idx = st.accounts.iter().position(|a| {
                (!a.cfg.steam_id.is_empty() && a.cfg.steam_id == steam_id)
                    || (a.cfg.steam_id.is_empty() && !name.is_empty() && a.cfg.account_name.to_lowercase() == name)
            });
            if let Some(i) = idx {
                let mut old = st.accounts.remove(i);
                acct.cfg.mode = old.cfg.mode.clone();
                acct.cfg.idle_apps = old.cfg.idle_apps.clone();
                acct.cfg.settings = old.cfg.settings.clone();
                acct.cfg.persona = old.cfg.persona;
                acct.names = std::mem::take(&mut old.names);
                old.dispose();
                acct.log("info", "This account was already added. Its settings were kept.");
                acct.apply_persona();
                st.accounts.insert(i, acct);
            } else {
                st.accounts.push(acct);
            }
            st.last_added = (Some(id.to_string()), st.last_added.1 + 1);
            st.save();
        }
        self.changed();
    }

    /// Every sign-in runs on a separate "pending" account until Steam accepts it.
    fn pending_id(&self) -> Res<String> {
        let mut st = self.lock();
        if let Some(p) = &st.pending {
            if p.connecting || ["loggingIn", "guard"].contains(&p.auth.status) {
                return Err("Already signing in. Finish or cancel that first.".into());
            }
            return Ok(p.cfg.id.clone());
        }
        let acct = Account::new(AccountRecord::default());
        let id = acct.cfg.id.clone();
        st.pending = Some(acct);
        Ok(id)
    }

    pub fn login(self: &Arc<Self>, username: &str, password: &str) -> Res {
        let username = username.trim().to_string();
        if username.is_empty() || password.is_empty() {
            return Err("Enter your Steam account name and password.".into());
        }
        let id = self.pending_id()?;
        let password = password.to_string();
        let (tx, rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        self.with(&id, |a| {
            a.cancel_flow();
            a.cfg.account_name = username.clone();
            a.using_token = false;
            a.connecting = true;
            a.auth.status = "loggingIn";
            a.auth.error = None;
            a.auth.guard = None;
            a.auth.qr = None;
            a.guard_tx = Some(tx);
            a.flow_cancel = Some(cancel.clone());
            a.log("info", format!("Signing in as {username}…"));
        });
        let hub = self.clone();
        spawn(async move {
            let flow = hub.clone().password_flow(id.clone(), username, password, rx);
            let res = tokio::select! {
                _ = cancel.cancelled() => return,
                r = timeout(Duration::from_secs(600), flow) => r,
            };
            match res {
                Ok(Ok(conn)) => hub.on_logged_on(&id, conn),
                Ok(Err(e)) => {
                    let fail = describe_login_error(&e, false);
                    hub.on_login_failed(&id, fail);
                }
                Err(_) => hub.on_login_failed(&id, LoginFail { message: "The sign-in timed out. Please try again.".into(), retry: false, bad_token: false }),
            }
        });
        Ok(())
    }

    async fn password_flow(
        self: Arc<Self>,
        id: String,
        username: String,
        password: String,
        mut codes: mpsc::UnboundedReceiver<String>,
    ) -> Result<Connection, ConnectionError> {
        let list = server_list().await?;
        let mut un = UnAuthenticatedConnection::connect(&list).await?;
        let guard_data = config::load_guard(&username);
        let mut session = un.begin_password(&username, &password, guard_data.as_deref(), MACHINE_NAME).await?;
        drop(password);

        let code_kind = session.code_type().map(|(k, detail)| (matches!(k, GuardTokenType::Email), detail));
        if code_kind.is_some() || session.device_confirmation() {
            let (email, domain) = code_kind.clone().unwrap_or((false, String::new()));
            let has_code = code_kind.is_some();
            self.with(&id, |a| {
                a.auth.status = "guard";
                a.auth.guard = Some(Guard {
                    kind: if email { "email" } else { "mobile" },
                    domain: (email && !domain.is_empty()).then(|| domain.clone()),
                    last_code_wrong: false,
                    code: has_code,
                });
                if email {
                    a.log("info", format!("Steam Guard code sent to your email{}.", if domain.is_empty() { String::new() } else { format!(" at {domain}") }));
                } else {
                    a.log("info", "Enter the code from the Steam Mobile app, or approve the sign-in there.");
                }
            });
        }

        let (account_name, refresh_token, new_guard) = loop {
            tokio::select! {
                Some(code) = codes.recv() => {
                    let email = code_kind.as_ref().map(|(e, _)| *e).unwrap_or(false);
                    let kind = if email { GuardTokenType::Email } else { GuardTokenType::Device };
                    match un.submit_guard_code(&session, &code, kind).await {
                        Ok(()) => {}
                        Err(NetworkError::ApiError(_)) => {
                            self.with(&id, |a| {
                                a.auth.status = "guard";
                                if let Some(g) = &mut a.auth.guard { g.last_code_wrong = true; }
                                a.log("warn", "That Steam Guard code was not accepted. Try again.");
                            });
                        }
                        Err(e) => return Err(e.into()),
                    }
                }
                _ = sleep(session.interval) => {
                    match un.poll_auth(&mut session).await? {
                        PollStatus::Done { account_name, refresh_token, new_guard_data } => break (account_name, refresh_token, new_guard_data),
                        PollStatus::Pending { .. } => {}
                    }
                }
            }
        };
        if let Some(g) = new_guard {
            config::store_guard(&username, &g);
        }
        let account = if account_name.is_empty() { username.clone() } else { account_name };
        let opts = self
            .with(&id, |a| {
                a.cfg.account_name = account.clone();
                a.cfg.refresh_token = refresh_token.clone();
                a.auth.status = "loggingIn";
                a.auth.guard = None;
                a.using_token = true;
                LogonOptions { logon_id: a.cfg.logon_id, machine_name: MACHINE_NAME.into(), client_os_type: WINDOWS_10 }
            })
            .ok_or(ConnectionError::Aborted)?;
        un.logon(&account, &refresh_token, &opts).await
    }

    pub fn submit_guard(&self, code: &str) -> Res {
        let code = code.trim().to_uppercase();
        let mut st = self.lock();
        let p = st.pending.as_mut().ok_or("Steam is not waiting for a code right now.")?;
        let tx = p.guard_tx.clone().filter(|_| p.auth.status == "guard").ok_or("Steam is not waiting for a code right now.")?;
        if code.len() != 5 || !code.chars().all(|c| c.is_ascii_alphanumeric()) {
            return Err("Steam Guard codes are 5 letters or numbers.".into());
        }
        p.auth.status = "loggingIn";
        drop(st);
        let _ = tx.send(code);
        self.changed();
        Ok(())
    }

    /// Sign in by scanning a QR code with the Steam Mobile app.
    pub fn start_qr(self: &Arc<Self>) -> Res {
        let id = self.pending_id()?;
        let cancel = CancellationToken::new();
        self.with(&id, |a| {
            a.cancel_flow();
            a.flow_cancel = Some(cancel.clone());
        });
        let hub = self.clone();
        spawn(async move { hub.run_qr(id, cancel).await });
        Ok(())
    }

    async fn run_qr(self: Arc<Self>, id: String, cancel: CancellationToken) {
        let mut renews = QR_AUTO_RENEWS;
        loop {
            self.with(&id, |a| {
                a.auth.status = "qr";
                a.auth.error = None;
                a.auth.guard = None;
                a.auth.qr = Some(Qr { svg: None, scanned: false, expired: false, expires_at: None });
            });
            let attempt = async {
                let list = server_list().await?;
                let un = UnAuthenticatedConnection::connect(&list).await?;
                let mut session = un.begin_qr(MACHINE_NAME).await?;
                let set_code = |url: &str| {
                    let svg = qr_svg(url);
                    self.with(&id, |a| {
                        if let Some(q) = &mut a.auth.qr {
                            q.svg = svg;
                            q.expires_at = Some(now_ms() + QR_LIFETIME.as_millis() as u64);
                        }
                    });
                };
                set_code(session.challenge_url.as_deref().unwrap_or_default());
                let mut deadline = tokio::time::Instant::now() + QR_LIFETIME;
                let mut scanned = false;
                loop {
                    sleep(session.interval).await;
                    if tokio::time::Instant::now() > deadline {
                        return Ok::<_, ConnectionError>(QrEnd::Expired { scanned });
                    }
                    match un.poll_auth(&mut session).await {
                        Ok(PollStatus::Done { account_name, refresh_token, .. }) => {
                            return Ok(QrEnd::Done { un, account_name, refresh_token });
                        }
                        Ok(PollStatus::Pending { scanned: s, new_challenge_url }) => {
                            if s && !scanned {
                                scanned = true;
                                self.with(&id, |a| {
                                    if let Some(q) = &mut a.auth.qr {
                                        q.scanned = true;
                                    }
                                    a.log("info", "QR code scanned. Approve the sign-in in the Steam Mobile app.");
                                });
                            }
                            if let Some(url) = new_challenge_url {
                                set_code(&url);
                                deadline = tokio::time::Instant::now() + QR_LIFETIME;
                            }
                        }
                        Err(NetworkError::ApiError(r)) if r as i32 == 9 => {
                            return Err(ConnectionError::Network(NetworkError::ApiError(r)));
                        }
                        Err(NetworkError::ApiError(_)) => return Ok(QrEnd::Expired { scanned }),
                        Err(e) => return Err(e.into()),
                    }
                }
            };
            let result = tokio::select! {
                _ = cancel.cancelled() => return,
                r = attempt => r,
            };
            match result {
                Ok(QrEnd::Expired { scanned }) => {
                    if !scanned && renews > 0 {
                        renews -= 1;
                        continue;
                    }
                    self.with(&id, |a| {
                        if let Some(q) = &mut a.auth.qr {
                            q.expired = true;
                        }
                        a.flow_cancel = None;
                    });
                    return;
                }
                Ok(QrEnd::Done { un, account_name, refresh_token }) => {
                    let opts = self.with(&id, |a| {
                        a.cfg.account_name = if account_name.is_empty() { a.cfg.account_name.clone() } else { account_name.clone() };
                        a.cfg.refresh_token = refresh_token.clone();
                        a.using_token = true;
                        a.connecting = true;
                        a.auth.status = "loggingIn";
                        a.auth.qr = None;
                        a.log("success", format!("Approved on your phone{}.", if account_name.is_empty() { String::new() } else { format!(" for {account_name}") }));
                        LogonOptions { logon_id: a.cfg.logon_id, machine_name: MACHINE_NAME.into(), client_os_type: WINDOWS_10 }
                    });
                    let Some(opts) = opts else { return };
                    let name = self.with(&id, |a| a.cfg.account_name.clone()).unwrap_or_default();
                    let res = tokio::select! {
                        _ = cancel.cancelled() => return,
                        r = timeout(LOGIN_TIMEOUT, un.logon(&name, &refresh_token, &opts)) => r,
                    };
                    match res {
                        Ok(Ok(conn)) => self.on_logged_on(&id, conn),
                        Ok(Err(e)) => self.on_login_failed(&id, describe_login_error(&e, false)),
                        Err(_) => self.on_login_failed(&id, LoginFail { message: "Steam took too long to answer.".into(), retry: false, bad_token: false }),
                    }
                    return;
                }
                Err(e) => {
                    let fail = describe_login_error(&e, false);
                    self.with(&id, |a| {
                        a.auth.status = "loggedOut";
                        a.auth.qr = None;
                        a.flow_cancel = None;
                        let msg = if fail.message.contains("denied") { fail.message.clone() } else { format!("QR sign-in failed: {}", fail.message) };
                        a.auth.error = Some(msg.clone());
                        a.log("error", msg);
                    });
                    return;
                }
            }
        }
    }

    pub fn cancel_login(&self) {
        let mut st = self.lock();
        if let Some(mut p) = st.pending.take() {
            p.dispose();
        }
        drop(st);
        self.changed();
    }

    pub fn remove_account(&self, id: &str) -> Res {
        let mut st = self.lock();
        let i = st.accounts.iter().position(|a| a.cfg.id == id).ok_or("That account no longer exists.")?;
        let mut a = st.accounts.remove(i);
        a.dispose();
        st.save();
        drop(st);
        self.changed();
        Ok(())
    }

    // ----------------------------------------------------------- online status

    pub fn set_persona(&self, id: &str, state: u8) -> Res {
        self.account(id)?;
        if !PERSONAS.iter().any(|(v, _)| *v == state) {
            return Err("Unknown status.".into());
        }
        self.with_save(id, |a| {
            a.cfg.persona = state;
            a.apply_persona();
            a.log("info", format!("Status set to {}.", persona_name(state)));
        });
        Ok(())
    }

    // -------------------------------------------------------- key redemption

    pub fn redeem_keys(self: &Arc<Self>, id: &str, list: &[String]) -> Res {
        self.account(id)?;
        let mut keys: Vec<String> = Vec::new();
        for k in list {
            let k = k.trim().to_uppercase();
            if !k.is_empty() && !keys.contains(&k) {
                keys.push(k);
            }
        }
        if let Some(bad) = keys.iter().find(|k| !is_steam_key(k)) {
            return Err(format!("\"{bad}\" doesn't look like a Steam key."));
        }
        if keys.is_empty() {
            return Err("No keys found.".into());
        }
        if keys.len() > MAX_KEYS {
            return Err(format!("Redeem at most {MAX_KEYS} keys at a time."));
        }
        let tag = self
            .with(id, |a| {
                if !a.logged_in() {
                    return Err("This account is not signed in.".to_string());
                }
                if a.redeem.as_ref().is_some_and(|r| r.running) {
                    return Err("Already redeeming keys on this account.".to_string());
                }
                a.redeem_gen += 1;
                a.redeem = Some(Redeem {
                    running: true,
                    tag: a.redeem_gen,
                    results: keys.iter().map(|k| RedeemResult { key: k.clone(), status: "pending", message: String::new(), items: Vec::new() }).collect(),
                });
                a.log("info", format!("Redeeming {}…", plural(keys.len(), "key")));
                Ok(a.redeem_gen)
            })
            .ok_or("That account no longer exists.")??;
        let hub = self.clone();
        let id = id.to_string();
        spawn(async move { hub.run_redeem(id, tag, keys.len()).await });
        Ok(())
    }

    async fn run_redeem(self: Arc<Self>, id: String, tag: u64, count: usize) {
        for i in 0..count {
            // Grab the key and connection, or stop if the job was cancelled.
            let step = self.with(&id, |a| {
                let logged_in = a.logged_in();
                let conn = a.conn.clone();
                let r = a.redeem.as_mut().filter(|r| r.tag == tag)?;
                if !logged_in {
                    for x in r.results.iter_mut().skip(i).filter(|x| x.status == "pending") {
                        x.status = "skipped";
                        x.message = "Not tried: the account was signed out.".into();
                    }
                    return Some(None);
                }
                r.results[i].status = "working";
                Some(Some((r.results[i].key.clone(), conn?)))
            });
            let Some(Some(step)) = step else {
                if matches!(step, Some(None)) {
                    break;
                }
                return; // cancelled or account removed
            };
            let Some((key, conn)) = step else { break };

            let msg = CMsgClientRegisterKey { key: Some(key.clone()), ..Default::default() };
            let res = timeout(Duration::from_secs(30), conn.job_ignoring_result::<_, CMsgClientPurchaseResponse>(msg)).await;
            let (ok, message, items, rate_limited) = match res {
                Ok(Ok(r)) => {
                    let items = web::receipt_items(r.purchase_receipt_info());
                    let detail = r.purchase_result_details();
                    if r.eresult() == 1 {
                        (true, "Activated".to_string(), items, false)
                    } else {
                        let msg = redeem_message(detail).map(String::from).unwrap_or_else(|| {
                            let code = r.eresult();
                            format!("Steam rejected this key (code {code}, detail {detail}).")
                        });
                        (false, msg, items, detail == 53 || detail == 46)
                    }
                }
                Ok(Err(e)) => (false, format!("Couldn't reach Steam ({e})."), Vec::new(), false),
                Err(_) => (false, "Steam didn't answer in time.".into(), Vec::new(), false),
            };
            let alive = self.with(&id, |a| {
                let Some(r) = a.redeem.as_mut().filter(|r| r.tag == tag) else { return false };
                let x = &mut r.results[i];
                x.status = if ok { "ok" } else { "fail" };
                x.message = message.clone();
                x.items = items.clone();
                if rate_limited {
                    for y in r.results.iter_mut().skip(i + 1) {
                        y.status = "skipped";
                        y.message = "Not tried: Steam rate limit. Try again in about an hour.".into();
                    }
                }
                let masked = mask_key(&key);
                if ok {
                    let what = if items.is_empty() { "product activated".to_string() } else { items.join(", ") };
                    a.log("success", format!("Redeemed {masked}: {what}."));
                } else {
                    a.log("warn", format!("Couldn't redeem {masked}: {message}"));
                }
                true
            });
            if alive != Some(true) {
                return;
            }
            if rate_limited {
                break;
            }
            if i + 1 < count {
                sleep(REDEEM_GAP).await;
            }
        }
        self.with(&id, |a| {
            let Some(r) = a.redeem.as_mut().filter(|r| r.tag == tag) else { return };
            r.running = false;
            let ok = r.results.iter().filter(|x| x.status == "ok").count();
            let total = r.results.len();
            a.log(if ok > 0 { "success" } else { "info" }, format!("Key redemption finished: {ok} of {total} activated."));
        });
    }

    pub fn clear_redeem(&self, id: &str) -> Res {
        self.account(id)?;
        self.with(id, |a| {
            if a.redeem.as_ref().is_some_and(|r| r.running) {
                return Err("Wait for the current keys to finish.".to_string());
            }
            a.redeem = None;
            Ok(())
        })
        .unwrap_or(Ok(()))
    }

    // -------------------------------------------------------------- settings

    pub fn set_mode(self: &Arc<Self>, id: &str, mode: &str) -> Res {
        self.account(id)?;
        if mode != "farm" && mode != "idle" {
            return Err("Unknown mode.".into());
        }
        let names = self.with_save(id, |a| {
            if a.cfg.mode == mode {
                return None;
            }
            if a.running {
                a.stop(false);
            }
            a.cfg.mode = mode.to_string();
            a.log("info", if mode == "farm" { "Switched to Card Farm mode." } else { "Switched to Game Idler mode." });
            (mode == "idle" && a.logged_in()).then(|| a.cfg.idle_apps.clone())
        });
        if let Some(Some(ids)) = names {
            self.resolve_names(id, ids);
        }
        Ok(())
    }

    pub fn update_settings(self: &Arc<Self>, id: &str, input: &Value) -> Res {
        self.account(id)?;
        let num = |k: &str, min: f64, max: f64, cur: u32| -> u32 {
            input.get(k).and_then(Value::as_f64).filter(|v| v.is_finite()).map(|v| v.clamp(min, max).round() as u32).unwrap_or(cur)
        };
        let reschedule = self.with_save(id, |a| {
            let s = a.cfg.settings.clone();
            let mut next = s.clone();
            next.refresh_minutes = num("refreshMinutes", 1.0, 1440.0, s.refresh_minutes);
            next.check_minutes = num("checkMinutes", 2.0, 1440.0, s.check_minutes);
            if let Some(o) = input.get("sortOrder").and_then(Value::as_str).filter(|o| ["most", "fewest", "playtime"].contains(o)) {
                next.sort_order = o.to_string();
            }
            let refresh_changed = next.refresh_minutes != s.refresh_minutes;
            let check_changed = next.check_minutes != s.check_minutes;
            let sort_changed = next.sort_order != s.sort_order;
            a.cfg.settings = next.clone();
            if refresh_changed {
                a.log("info", format!("Games will be reopened every {}.", plural(next.refresh_minutes as usize, "minute")));
            }
            let farming = a.running && a.cfg.mode == "farm";
            if farming && sort_changed && a.fill_active() {
                a.apply_playing();
            }
            (farming && refresh_changed, farming && check_changed, a.run_id)
        });
        if let Some((r, c, run)) = reschedule {
            if r {
                self.schedule_refresh(id, run);
            }
            if c {
                self.schedule_check(id, run);
            }
        }
        Ok(())
    }

    pub fn set_idle_apps(self: &Arc<Self>, id: &str, list: &[Value]) -> Res {
        self.account(id)?;
        let mut ids: Vec<u32> = Vec::new();
        for v in list {
            let n = v.as_u64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()));
            match n {
                Some(n) if n > 0 && n <= u32::MAX as u64 => {
                    if !ids.contains(&(n as u32)) {
                        ids.push(n as u32);
                    }
                }
                _ => return Err(format!("\"{v}\" is not a valid Steam app ID.")),
            }
        }
        if ids.len() > MAX_APPS {
            return Err(format!("Steam only allows {MAX_APPS} games at once. Remove {} to continue.", ids.len() - MAX_APPS));
        }
        let lookup = self.with_save(id, |a| {
            a.cfg.idle_apps = ids.clone();
            if a.running && a.cfg.mode == "idle" {
                if ids.is_empty() {
                    a.stop(false);
                } else {
                    let now = now_ms();
                    let prev: HashMap<u32, Option<u64>> = a.active.iter().map(|g| (g.appid, g.started_at)).collect();
                    a.active = ids
                        .iter()
                        .map(|appid| Game {
                            appid: *appid,
                            name: a.name_of(*appid),
                            drops: None,
                            hours: None,
                            started_at: prev.get(appid).copied().flatten().or(Some(now)),
                        })
                        .collect();
                    a.apply_playing();
                }
            }
            a.logged_in()
        });
        if lookup == Some(true) {
            self.resolve_names(id, ids);
        }
        Ok(())
    }

    /// Looks up game names for app IDs (cosmetic only).
    fn resolve_names(self: &Arc<Self>, id: &str, appids: Vec<u32>) {
        let Some((missing, conn)) = self.with(id, |a| {
            let missing: Vec<u32> = appids.iter().copied().filter(|x| !a.names.contains_key(x)).collect();
            (missing, a.conn.clone())
        }) else {
            return;
        };
        let Some(conn) = conn.filter(|_| !missing.is_empty()) else { return };
        let hub = self.clone();
        let id = id.to_string();
        spawn(async move {
            let req = CStoreBrowse_GetItems_Request {
                ids: missing.iter().map(|x| StoreItemID { appid: Some(*x), ..Default::default() }).collect(),
                context: Some(StoreBrowseContext {
                    language: Some("english".into()),
                    country_code: Some("US".into()),
                    ..Default::default()
                })
                .into(),
                data_request: Some(StoreBrowseItemDataRequest::default()).into(),
                ..Default::default()
            };
            let Ok(Ok(res)) = timeout(Duration::from_secs(20), conn.service_method(req)).await else { return };
            hub.with(&id, |a| {
                for item in &res.store_items {
                    if !item.name().is_empty() {
                        a.names.insert(item.id(), item.name().to_string());
                    }
                }
                for x in &missing {
                    a.names.entry(*x).or_insert_with(|| format!("App {x}"));
                }
                let names = a.names.clone();
                for g in &mut a.active {
                    if let Some(n) = names.get(&g.appid) {
                        g.name = n.clone();
                    }
                }
            });
        });
    }

    // ---------------------------------------------------------------- running

    pub async fn start(self: &Arc<Self>, id: &str) -> Res {
        self.account(id)?;
        let run = self
            .with(id, |a| {
                if !a.logged_in() {
                    return Err("Sign in to Steam first.".to_string());
                }
                if a.running {
                    return Ok(None);
                }
                a.run_id += 1;
                a.running = true;
                a.paused = a.blocked;
                a.started_at = Some(now_ms());
                a.cards_dropped = 0;
                a.active.clear();
                if a.cfg.mode == "idle" {
                    if a.cfg.idle_apps.is_empty() {
                        a.running = false;
                        return Err("Add at least one game app ID first.".to_string());
                    }
                    let now = now_ms();
                    a.active = a
                        .cfg
                        .idle_apps
                        .iter()
                        .take(MAX_APPS)
                        .map(|appid| Game { appid: *appid, name: a.name_of(*appid), drops: None, hours: None, started_at: Some(now) })
                        .collect();
                    a.apply_playing();
                    a.log("success", format!("Idling {}.", plural(a.active.len(), "game")));
                    if a.paused {
                        a.log("warn", "You're in a game. Idling starts once you stop playing.");
                    }
                    return Ok(None);
                }
                a.log("info", "Checking your badges for remaining card drops…");
                Ok(Some(a.run_id))
            })
            .ok_or("That account no longer exists.")??;
        let Some(run) = run else { return Ok(()) };
        if let Err(e) = self.farm_check(id, run, true).await {
            self.with(id, |a| {
                if a.run_id == run {
                    a.log("error", e.clone());
                    a.stop(true);
                }
            });
            return Ok(());
        }
        let still = self.with(id, |a| a.run_id == run && a.running).unwrap_or(false);
        if still {
            self.schedule_refresh(id, run);
            self.schedule_check(id, run);
        }
        Ok(())
    }

    pub fn stop(&self, id: &str) -> Res {
        self.account(id)?;
        self.with(id, |a| {
            a.stop(false);
        });
        Ok(())
    }

    pub async fn start_all(self: &Arc<Self>) -> Res {
        let ready: Vec<String> = self.lock().accounts.iter().filter(|a| a.logged_in() && !a.running).map(|a| a.cfg.id.clone()).collect();
        if ready.is_empty() {
            return Err("No signed-in accounts are waiting to start.".into());
        }
        let results = futures_util::future::join_all(ready.iter().map(|id| self.start(id))).await;
        let failed: Vec<&String> = results.iter().filter_map(|r| r.as_ref().err()).collect();
        if failed.len() == ready.len() {
            return Err(failed[0].clone());
        }
        Ok(())
    }

    pub fn stop_all(&self) {
        {
            let mut st = self.lock();
            for a in st.accounts.iter_mut().filter(|a| a.running) {
                a.stop(false);
            }
        }
        self.changed();
    }

    pub async fn check_now(self: &Arc<Self>, id: &str) -> Res {
        self.account(id)?;
        let run = self
            .with(id, |a| {
                if !a.running || a.cfg.mode != "farm" {
                    return Err("Start the card farm first.".to_string());
                }
                Ok((!a.scanning).then_some(a.run_id))
            })
            .ok_or("That account no longer exists.")??;
        let Some(run) = run else { return Ok(()) };
        match self.farm_check(id, run, false).await {
            Ok(()) => {
                if self.with(id, |a| a.run_id == run && a.running).unwrap_or(false) {
                    self.schedule_check(id, run);
                }
            }
            Err(e) => {
                self.with(id, |a| a.log("warn", format!("Drop check failed: {e}")));
            }
        }
        Ok(())
    }

    fn schedule_refresh(self: &Arc<Self>, id: &str, run: u64) {
        let Some((tag, delay)) = self.with(id, |a| {
            a.refresh_gen += 1;
            let delay = Duration::from_secs(a.cfg.settings.refresh_minutes as u64 * 60);
            a.next_refresh_at = Some(now_ms() + delay.as_millis() as u64);
            (a.refresh_gen, delay)
        }) else {
            return;
        };
        let hub = self.clone();
        let id = id.to_string();
        spawn(async move {
            sleep(delay).await;
            let ok = |hub: &Hub| hub.with(&id, |a| a.run_id == run && a.refresh_gen == tag).unwrap_or(false);
            if !ok(&hub) {
                return;
            }
            // Close every game, wait, then open them again.
            let conn = hub.with(&id, |a| {
                if a.logged_in() && !a.paused && !a.active.is_empty() {
                    a.restarting = true;
                    a.conn.clone()
                } else {
                    None
                }
            });
            if let Some(Some(conn)) = conn {
                let _ = conn.send_with_kind(games_msg(&[]), EMsg::k_EMsgClientGamesPlayedWithDataBlob).await;
                sleep(RESTART_PAUSE).await;
                if !ok(&hub) {
                    return;
                }
                hub.with(&id, |a| {
                    a.restarting = false;
                    if a.paused {
                        return; // you started a game while ours were closed
                    }
                    a.apply_playing();
                    let n = a.active.len();
                    a.log("info", format!("Refreshed {} (closed and reopened).", plural(n, "game")));
                });
            }
            if ok(&hub) {
                hub.schedule_refresh(&id, run);
            }
        });
    }

    fn schedule_check(self: &Arc<Self>, id: &str, run: u64) {
        let Some((tag, delay)) = self.with(id, |a| {
            a.check_gen += 1;
            let delay = Duration::from_secs(a.cfg.settings.check_minutes as u64 * 60);
            a.next_check_at = Some(now_ms() + delay.as_millis() as u64);
            (a.check_gen, delay)
        }) else {
            return;
        };
        let hub = self.clone();
        let id = id.to_string();
        spawn(async move {
            sleep(delay).await;
            let ok = |hub: &Hub| hub.with(&id, |a| a.run_id == run && a.check_gen == tag).unwrap_or(false);
            if !ok(&hub) {
                return;
            }
            let logged_in = hub.with(&id, |a| a.logged_in()).unwrap_or(false);
            if logged_in {
                if let Err(e) = hub.farm_check(&id, run, false).await {
                    hub.with(&id, |a| a.log("warn", format!("Drop check failed: {e}. Will try again later.")));
                }
            }
            if ok(&hub) && hub.with(&id, |a| a.running).unwrap_or(false) {
                hub.schedule_check(&id, run);
            }
        });
    }

    // ------------------------------------------------------------- card farm

    async fn farm_check(self: &Arc<Self>, id: &str, run: u64, initial: bool) -> Res {
        self.with(id, |a| a.scanning = true);
        let result = self.scan_badges(id).await;
        let games = match result {
            Ok(g) => g,
            Err(e) => {
                self.with(id, |a| {
                    if a.run_id == run {
                        a.scanning = false;
                    }
                });
                return Err(e);
            }
        };
        self.with(id, |a| {
            if a.run_id != run {
                return;
            }
            a.scanning = false;
            a.last_check_at = Some(now_ms());
            for g in &games {
                a.names.insert(g.appid, g.name.clone());
            }

            if !initial {
                let prev: HashMap<u32, u32> = a.farm_games.iter().map(|g| (g.appid, g.drops)).collect();
                for g in &games {
                    if let Some(before) = prev.get(&g.appid).copied() {
                        if before > g.drops {
                            let got = before - g.drops;
                            a.cards_dropped += got;
                            let left = if g.drops > 0 { format!(" ({} left)", g.drops) } else { " (all drops done)".into() };
                            a.log("success", format!("+{} from {}{left}.", plural(got as usize, "card"), g.name));
                        }
                    }
                }
                // Games that were being farmed but no longer appear at all are finished.
                let gone: Vec<web::BadgeGame> = a.farm_games.iter().filter(|g| !games.iter().any(|x| x.appid == g.appid)).cloned().collect();
                for g in gone {
                    a.cards_dropped += g.drops;
                    a.log("success", format!("{} has no card drops left.", g.name));
                }
            }

            a.farm_games = games.iter().filter(|g| g.drops > 0).cloned().collect();
            let total: u32 = a.farm_games.iter().map(|g| g.drops).sum();
            if a.farm_games.is_empty() {
                a.log("success", if initial { "No card drops left on this account. Nothing to farm." } else { "All card drops collected! Farming finished." });
                a.stop(true);
                return;
            }
            if initial {
                let n = a.farm_games.len();
                a.log("info", format!("Found {} across {}.", plural(total as usize, "card drop"), plural(n, "game")));
            }
            let changed = a.fill_active();
            if initial || changed {
                a.apply_playing();
                let queued = a.farm_games.len() - a.active.len();
                let q = if queued > 0 { format!(", {queued} waiting in queue") } else { String::new() };
                a.log(if initial { "success" } else { "info" }, format!("Farming {} at once{q}.", plural(a.active.len(), "game")));
                if initial && a.paused {
                    a.log("warn", "You're in a game. Farming starts once you stop playing.");
                }
            }
        });
        Ok(())
    }

    async fn scan_badges(self: &Arc<Self>, id: &str) -> Res<Vec<web::BadgeGame>> {
        let steam_id = self.with(id, |a| a.auth.steam_id.clone()).unwrap_or_default();
        if steam_id.is_empty() {
            return Err("Not signed in.".into());
        }
        let mut by_app: Vec<web::BadgeGame> = Vec::new();
        let mut page = 1;
        let mut pages = 1;
        loop {
            let html = self.badge_page(id, &steam_id, page).await?;
            let parsed = web::parse_badge_page(&html);
            if page == 1 {
                pages = parsed.pages;
            }
            for g in parsed.games {
                match by_app.iter_mut().find(|x| x.appid == g.appid) {
                    Some(x) if g.drops > x.drops => *x = g,
                    Some(_) => {}
                    None => by_app.push(g),
                }
            }
            page += 1;
            if page > pages {
                break;
            }
            sleep(Duration::from_millis(700)).await;
        }
        for g in &mut by_app {
            if g.name.is_empty() {
                g.name = format!("App {}", g.appid);
            }
        }
        Ok(by_app)
    }

    /// Fetches one badge page, signing in to Steam Community first if needed.
    async fn badge_page(self: &Arc<Self>, id: &str, steam_id: &str, page: u32) -> Res<String> {
        for attempt in 0..2 {
            let cookies = match self.with(id, |a| a.cookies.clone()).flatten() {
                Some(c) => c,
                None => {
                    let c = self.web_sign_in(id, steam_id).await?;
                    self.with(id, |a| a.cookies = Some(c.clone()));
                    c
                }
            };
            let html = web::fetch_badge_page(steam_id, page, &cookies).await?;
            if web::parse_badge_page_signed_in(&html) {
                return Ok(html);
            }
            self.with(id, |a| a.cookies = None);
            if attempt == 1 {
                break;
            }
        }
        Err("Couldn't sign in to your badge page. Steam Community may be down.".into())
    }

    async fn web_sign_in(self: &Arc<Self>, id: &str, steam_id: &str) -> Res<String> {
        let (token, conn) = self.with(id, |a| (a.cfg.refresh_token.clone(), a.conn.clone())).ok_or("Not signed in.")?;
        match web::community_cookies(steam_id, &token).await {
            Ok(c) => Ok(c),
            Err(first) => {
                // Fallback: a web access token from Steam.
                let conn = conn.ok_or(first.clone())?;
                let req = CAuthentication_AccessToken_GenerateForApp_Request {
                    refresh_token: Some(token),
                    steamid: steam_id.parse().ok(),
                    ..Default::default()
                };
                match timeout(Duration::from_secs(20), conn.service_method(req)).await {
                    Ok(Ok(res)) if !res.access_token().is_empty() => Ok(web::cookies_from_access_token(steam_id, res.access_token())),
                    _ => Err(format!("Timed out signing in to Steam Community: {first}")),
                }
            }
        }
    }

    // ---------------------------------------------------------------- shutdown

    pub async fn shutdown(&self) {
        let conns: Vec<Connection> = {
            let mut st = self.lock();
            if let Some(mut p) = st.pending.take() {
                p.dispose();
            }
            st.accounts
                .iter_mut()
                .filter_map(|a| {
                    a.cancel_flow();
                    a.run_id += 1;
                    a.disposed = true;
                    a.relogin_gen += 1;
                    a.conn.take()
                })
                .collect()
        };
        let closing = conns.into_iter().map(|c| async move {
            let _ = c.send_with_kind(games_msg(&[]), EMsg::k_EMsgClientGamesPlayedWithDataBlob).await;
            c.close().await;
        });
        let _ = timeout(Duration::from_secs(4), futures_util::future::join_all(closing)).await;
    }
}

enum QrEnd {
    Expired { scanned: bool },
    Done { un: UnAuthenticatedConnection, account_name: String, refresh_token: String },
}

fn qr_svg(url: &str) -> Option<String> {
    use qrcode::render::svg;
    let code = qrcode::QrCode::with_error_correction_level(url.as_bytes(), qrcode::EcLevel::M).ok()?;
    Some(
        code.render::<svg::Color>()
            .quiet_zone(true)
            .min_dimensions(200, 200)
            .dark_color(svg::Color("#0B0D14"))
            .light_color(svg::Color("#FFFFFF"))
            .build(),
    )
}

fn redeem_message(detail: i32) -> Option<&'static str> {
    Some(match detail {
        9 => "You already own this.",
        14 => "Invalid key.",
        15 => "This key was already used.",
        13 | 19 => "Region locked: not valid in your country.",
        24 => "You need to own the base game first.",
        50 => "This code has to be redeemed on the Steam website.",
        53 | 46 => "Steam rate limit reached.",
        44 => "This account is locked.",
        20 => "This account is blocked from redeeming keys.",
        _ => return None,
    })
}

// Silence an unused warning for the EResult re-export on some builds.
#[allow(dead_code)]
fn _eresult_used(e: EResult) -> i32 {
    e as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hub() -> Arc<Hub> {
        let mut a = Account::new(AccountRecord { id: "a".into(), refresh_token: "t".into(), ..Default::default() });
        a.auth.status = "loggedIn";
        a.running = true;
        Arc::new(Hub {
            state: Mutex::new(HubState { accounts: vec![a], pending: None, last_added: (None, 0) }),
            changed: tokio::sync::Notify::new(),
        })
    }

    /// (paused, resume pending, resume_gen)
    fn st(h: &Hub) -> (bool, bool, u64) {
        h.with("a", |a| (a.paused, a.resume_at.is_some(), a.resume_gen)).unwrap()
    }

    #[test]
    fn resumes_after_playing() {
        let h = hub();
        h.on_playing_state("a", 0, true, 730);
        assert!(matches!(st(&h), (true, false, _)));
        h.on_playing_state("a", 0, false, 0);
        let (paused, pending, tag) = st(&h);
        assert!(paused && pending);
        h.on_playing_state("a", 0, false, 0); // a repeat must not restart the countdown
        assert_eq!(st(&h).2, tag);
        h.finish_resume("a", tag);
        assert!(matches!(st(&h), (false, false, _)));
    }

    #[test]
    fn starting_another_game_cancels_the_resume() {
        let h = hub();
        h.on_playing_state("a", 0, true, 730);
        h.on_playing_state("a", 0, false, 0);
        let tag = st(&h).2;
        h.on_playing_state("a", 0, true, 440);
        h.finish_resume("a", tag);
        assert!(matches!(st(&h), (true, false, _)));
    }

    #[test]
    fn stays_paused_after_reconnect_while_playing() {
        let h = hub();
        // Kicked by the game launch, then signed in again.
        h.with("a", |a| a.paused = true);
        h.resume_after_logon("a", 0);
        let tag = st(&h).2;
        assert!(st(&h).1);
        h.on_playing_state("a", 0, true, 730); // still in the game
        h.finish_resume("a", tag);
        assert!(matches!(st(&h), (true, false, _)));
        h.on_playing_state("a", 0, false, 0);
        h.finish_resume("a", st(&h).2);
        assert!(!st(&h).0);
    }

    #[test]
    fn stop_cancels_the_resume() {
        let h = hub();
        h.on_playing_state("a", 0, true, 730);
        h.on_playing_state("a", 0, false, 0);
        let tag = st(&h).2;
        h.stop("a").unwrap();
        h.finish_resume("a", tag);
        assert_eq!(h.with("a", |a| (a.running, a.paused, a.resume_at)), Some((false, false, None)));
    }
}
