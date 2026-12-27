//! OrkoWallet – Grin: Tauri shell over `orko-grin-core`.
//!
//! Layout on disk (app data dir):
//!   settings.json                       global settings
//!   wallets/<network>/<id>/meta.json    our per-wallet metadata (name, connection, confirmations)
//!   wallets/<network>/<id>/...          a normal grin-wallet top level dir (wallet_data, toml, tor)
//!   node/<network>/chain_data           integrated node
//!
//! Every wallet/node call runs on its own plain OS thread (`blocking`): the grin crates start
//! their own runtimes and call `block_on`, which panics on a tokio worker thread.
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use orko_grin_core::node::{IntegratedNode, NodeSettings, NodeView};
use orko_grin_core::tor::{TorBundle, TorStatus};
use orko_grin_core::{
    amount_from_hr_string, amount_to_hr_string, Network, ProcessOutcome, ReceiveOutcome,
    SendOutcome, Settings, SlateState, TorMode, Wallet,
};
use serde::{Deserialize, Serialize};
use tauri::{Manager, State};

/// Public nodes that answered on 2026-11-14 (main.gri.mw and grincoin.org are the defaults Grim
/// ships, plus the community node grinnode.live). The wallet fails over between them on errors.
fn builtin_nodes(n: Network) -> Vec<String> {
    let v: &[&str] = match n {
        // api.grin.money, api.grinnode.org and testapi.grin.money are community nodes offered by noobvie
        // (issue #1); they serve the standard /v2/foreign API. Health ordering and failover handle outages.
        Network::Mainnet => &[
            "https://main.gri.mw",
            "https://grincoin.org",
            "https://grinnode.live:3413",
            "https://api.grin.money",
            "https://api.grinnode.org",
        ],
        Network::Testnet => &["https://test.gri.mw", "https://testnet.grincoin.org", "https://testapi.grin.money"],
        Network::Usernet => &["http://127.0.0.1:33413"],
    };
    v.iter().map(|s| s.to_string()).collect()
}

// ------------------------------------------------------------------ settings

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
struct NodeCfg {
    /// Start the integrated node when the app starts.
    autostart: bool,
    /// Extra peers, one "host:port" per line.
    peers: String,
    /// Only connect to `peers` (no DNS seeds). For private test networks.
    only_peers: bool,
    archive: bool,
    /// Fewer peers: less memory, CPU and bandwidth on small computers.
    light: bool,
    /// Share the node with other people's wallets (Foreign API on all interfaces).
    public: bool,
    /// Folder chosen for the chain data (empty = inside the app folder). The network name is added below it.
    dir: String,
}

impl Default for NodeCfg {
    fn default() -> Self {
        NodeCfg { autostart: false, peers: String::new(), only_peers: false, archive: false, light: false, public: false, dir: String::new() }
    }
}

/// How payments are built and broadcast, plus the password-before-send guard.
#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
struct SendCfg {
    /// Ask for the wallet password again before every payment.
    confirm_password: bool,
    /// Broadcast at once instead of Dandelion stem relay.
    fluff: bool,
    change_outputs: usize,
    /// "smallest" (fewest outputs that are enough) or "all".
    strategy: String,
    /// Drop an unmined transaction after this many blocks (0 = never).
    ttl_blocks: u64,
    /// When the recipient is offline, try again every minute instead of failing at once.
    retry: bool,
    /// For how many minutes (one attempt per minute).
    retry_minutes: u64,
    /// Confirmations an incoming payment needs before it counts as spendable (1-10, Grin default 10).
    min_confirmations: u64,
}

impl Default for SendCfg {
    fn default() -> Self {
        SendCfg { confirm_password: false, fluff: false, change_outputs: 1, strategy: "smallest".into(), ttl_blocks: 0, retry: true, retry_minutes: 30, min_confirmations: 10 }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
struct AppSettings {
    /// "mainnet" | "testnet" | "usernet" (usernet only for local tests).
    network: String,
    /// "system" | "dark" | "light"
    theme: String,
    /// Colour set: "grin" (black and yellow, the default) | "orko" (blue).
    palette: String,
    /// Desktop notification when a payment arrives or gets confirmed.
    notify_payments: bool,
    /// Desktop notification when the Tor address stops answering (and when it is back).
    notify_tor: bool,
    /// The close button hides the window to the system tray; the wallet keeps running and receiving.
    close_to_tray: bool,
    /// The close button asks first: quit completely or minimize (to the tray). Off after "don't ask again".
    close_ask: bool,
    /// The one-time "still running in the tray" notice was shown.
    tray_hint_shown: bool,
    /// "bundled" | "arti"
    tor: String,
    /// "none" | "obfs4" | "snowflake" | "custom"
    bridges: String,
    custom_bridges: String,
    /// "auto" (system language) | "tr" | "en"
    language: String,
    /// Lock the screen after this many idle minutes (0 = never). The wallet keeps receiving.
    auto_lock_minutes: u32,
    /// Nodes the user added, per network. They join the built-in ones in the failover pool.
    custom_nodes: BTreeMap<String, Vec<String>>,
    /// The node the user picked per network; wallets start on it and switch to it at once.
    preferred_node: BTreeMap<String, String>,
    node: NodeCfg,
    send: SendCfg,
    /// Last opened wallet id per network.
    last_wallet: BTreeMap<String, String>,
    /// Wallet folders to delete on the next start (they are locked while open).
    pending_delete: Vec<String>,
    /// "Slatepack only": the wallet uses no Tor at all (no onion address online, payments go and come
    /// as Slatepack texts). The node connection is not affected.
    tor_off: bool,
    /// Show the balance also in "btc" or "usdt" (mainnet only), "usdt" by default; "off" hides it. The price
    /// comes from Orkoswap's public ticker (one request at most every 5 minutes).
    price: String,
    /// Where the price comes from: "orkoswap" (last trade there), "coingecko" or "cmc" (market averages).
    price_source: String,
    /// Named addresses per network ("mainnet" -> list).
    contacts: BTreeMap<String, Vec<Contact>>,
    /// Wallets whose recovery phrase was checked (created here) or typed in (restored): no backup reminder.
    backup_ok: Vec<String>,
    /// Ask GitHub at start whether a newer release exists (off by default: it is a request to GitHub).
    update_check: bool,
    /// `grin:` links open this app (Windows: registered for the current user).
    grin_links: bool,
    /// Wallets watched with a view key, per network (read only), with the last balance seen.
    watches: BTreeMap<String, Vec<Watch>>,
}

#[derive(Clone, Serialize, Deserialize, Default)]
#[serde(default)]
struct Watch {
    id: String,
    name: String,
    key: String,
    /// First block height the scan reads from.
    since: u64,
    /// Last scan: balance (display string, "" = never scanned), unix seconds, chain height, coins.
    total: String,
    at: u64,
    tip: u64,
    outputs: Vec<ViewOutput>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Contact {
    name: String,
    address: String,
}

impl Default for AppSettings {
    fn default() -> Self {
        AppSettings {
            network: "mainnet".into(),
            theme: "system".into(),
            palette: "grin".into(),
            notify_payments: true,
            notify_tor: true,
            close_to_tray: true,
            close_ask: true,
            tray_hint_shown: false,
            tor: "bundled".into(),
            bridges: "none".into(),
            custom_bridges: String::new(),
            language: "auto".into(),
            auto_lock_minutes: 10,
            custom_nodes: BTreeMap::new(),
            preferred_node: BTreeMap::new(),
            node: NodeCfg::default(),
            send: SendCfg::default(),
            last_wallet: BTreeMap::new(),
            pending_delete: Vec::new(),
            tor_off: false,
            price: "usdt".into(),
            price_source: "orkoswap".into(),
            contacts: BTreeMap::new(),
            backup_ok: Vec::new(),
            update_check: false,
            grin_links: false,
            watches: BTreeMap::new(),
        }
    }
}

impl AppSettings {
    fn network(&self) -> Network {
        Network::parse(&self.network).unwrap_or(Network::Mainnet)
    }
    /// Built-in nodes of the current network followed by the user's own.
    fn pool_nodes(&self) -> Vec<String> {
        let mut v = builtin_nodes(self.network());
        for u in self.custom_nodes.get(&self.network).into_iter().flatten() {
            if !v.contains(u) {
                v.push(u.clone());
            }
        }
        v
    }
}

fn net_name(n: Network) -> &'static str {
    match n {
        Network::Mainnet => "mainnet",
        Network::Testnet => "testnet",
        Network::Usernet => "usernet",
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
struct WalletMeta {
    id: String,
    name: String,
    created: String,
    /// "auto" (node pool with failover) | "custom" (only `custom_url`) | "integrated" (own node).
    /// Older wallets carry "external", which means "auto".
    connection: String,
    /// The one node used when `connection` is "custom".
    custom_url: String,
    min_confirmations: u64,
    /// A chain scan that has not finished yet: (start height, delete unconfirmed). Resumed on open.
    scan_pending: Option<(u64, bool)>,
    /// Accounts the user removed from the list. Grin cannot delete an account (its keys come from the
    /// recovery phrase), so it is only hidden: its money and address stay, and it can be shown again.
    hidden_accounts: Vec<String>,
}

impl Default for WalletMeta {
    fn default() -> Self {
        WalletMeta {
            id: String::new(),
            name: "Cüzdan".into(),
            created: String::new(),
            connection: "auto".into(),
            custom_url: String::new(),
            min_confirmations: 10,
            hidden_accounts: Vec::new(),
            scan_pending: None,
        }
    }
}

// ------------------------------------------------------------------ state

#[derive(Default, Clone)]
struct RemoteCache {
    url: String,
    view: Option<NodeView>,
    version: String,
    error: String,
    at: Option<Instant>,
}

struct OpenWallet {
    meta: WalletMeta,
    wallet: Arc<Wallet>,
}

struct AppState {
    root: PathBuf,
    tor_bundle: TorBundle,
    settings: Mutex<AppSettings>,
    open: RwLock<Option<Arc<OpenWallet>>>,
    tor_ready_at: Mutex<Option<Instant>>,
    node: Arc<IntegratedNode>,
    remote: Mutex<RemoteCache>,
    scan: Mutex<ScanState>,
    /// Latest health check of the pool nodes of the current network.
    probes: Mutex<Vec<orko_grin_core::remote::NodeProbe>>,
    /// Screen lock. While set, every command that reads or spends wallet data refuses to run,
    /// not just the UI (the wallet itself keeps running, so payments still arrive).
    locked: std::sync::atomic::AtomicBool,
    /// The open wallet's onion address answered a test connection made over Tor.
    reachable: std::sync::atomic::AtomicBool,
    /// Payments waiting for an offline recipient (retried every minute), by transaction id.
    jobs: Mutex<HashMap<String, JobView>>,
    jobs_stop: std::sync::atomic::AtomicBool,
    jobs_active: std::sync::atomic::AtomicUsize,
    /// Consecutive wrong passwords and when the last one happened (slows brute forcing).
    guard: Mutex<(u32, Instant)>,
    /// Interface language as reported by the UI (tray menu and notifications are worded here).
    ui_lang: Mutex<String>,
    /// When this session last noticed money of the open wallet being spent on another device (unix
    /// seconds, 0 = never). The page shows a warning about using one wallet on two devices.
    elsewhere_at: std::sync::atomic::AtomicU64,
}

#[derive(Default, Clone, Serialize)]
struct ScanState {
    active: bool,
    error: String,
    /// Unix seconds when the last scan finished (0 = none yet).
    finished_at: u64,
}

type St<'a> = State<'a, Arc<AppState>>;

/// The Tor that comes with the app: `<resources>/tor` when packaged, else next to the program (also when only the
/// inner folder was unpacked, `tor/tor.exe`), else the vendored bundle of a development build.
fn find_tor(resources: PathBuf, exe_dir: Option<PathBuf>) -> TorBundle {
    let packaged = TorBundle { dir: resources.join("tor") };
    let mut all = vec![packaged.clone()];
    if let Some(d) = exe_dir {
        all.push(TorBundle { dir: d.join("tor") });
        all.push(TorBundle { dir: d });
    }
    all.push(TorBundle { dir: PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../vendor/tor-16.0.1")) });
    all.into_iter().find(|b| b.present()).unwrap_or(packaged)
}

impl AppState {
    fn net(&self) -> String {
        self.settings.lock().unwrap().network.clone()
    }
    fn wallets_dir(&self) -> PathBuf {
        self.root.join("wallets").join(self.net())
    }
    fn wallet_dir(&self, id: &str) -> Result<PathBuf, String> {
        if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return Err("geçersiz cüzdan".into());
        }
        Ok(self.wallets_dir().join(id))
    }
    fn read_meta(&self, id: &str) -> Result<WalletMeta, String> {
        let dir = self.wallet_dir(id)?;
        let mut m: WalletMeta = std::fs::read_to_string(dir.join("meta.json"))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        m.id = id.to_string();
        Ok(m)
    }
    fn write_meta(&self, m: &WalletMeta) -> Result<(), String> {
        let dir = self.wallet_dir(&m.id)?;
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let text = serde_json::to_string_pretty(m).map_err(|e| e.to_string())?;
        std::fs::write(dir.join("meta.json"), text).map_err(|e| e.to_string())
    }
    fn save_settings(&self) -> Result<(), String> {
        let s = self.settings.lock().unwrap().clone();
        let text = serde_json::to_string_pretty(&s).map_err(|e| e.to_string())?;
        std::fs::write(self.root.join("settings.json"), text).map_err(|e| e.to_string())
    }
    fn open(&self) -> Result<Arc<OpenWallet>, String> {
        if self.locked.load(std::sync::atomic::Ordering::SeqCst) {
            return Err("Cüzdan kilitli".into());
        }
        self.open.read().unwrap().clone().ok_or_else(|| "Açık cüzdan yok.".to_string())
    }
    /// Refuse password attempts for a growing time after the third wrong one in a row.
    fn throttle(&self) -> Result<(), String> {
        let g = self.guard.lock().unwrap();
        if g.0 >= 3 {
            let wait = 2u64.pow((g.0 - 2).min(5)).min(30);
            let passed = g.1.elapsed().as_secs();
            if passed < wait {
                return Err(format!("Çok fazla hatalı deneme. {} sn sonra yeniden dene.", wait - passed));
            }
        }
        Ok(())
    }
    fn attempt<T>(&self, r: Result<T, String>) -> Result<T, String> {
        let mut g = self.guard.lock().unwrap();
        match &r {
            Ok(_) => *g = (0, Instant::now()),
            Err(e) if e.contains("Parola yanlış") => *g = (g.0 + 1, Instant::now()),
            _ => {}
        }
        r
    }
    fn wallet(&self) -> Result<Arc<Wallet>, String> {
        Ok(self.open()?.wallet.clone())
    }
    fn builtin_bridges(&self, kind: &str) -> Vec<String> {
        let p = self.tor_bundle.dir.join("tor").join("pluggable_transports").join("pt_config.json");
        let Ok(text) = std::fs::read_to_string(p) else { return vec![] };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else { return vec![] };
        v["bridges"][kind]
            .as_array()
            .map(|a| a.iter().filter_map(|s| s.as_str().map(String::from)).collect())
            .unwrap_or_default()
    }
    fn bridge_lines(&self, s: &AppSettings) -> Vec<String> {
        match s.bridges.as_str() {
            "obfs4" | "snowflake" => self.builtin_bridges(&s.bridges),
            "custom" => s
                .custom_bridges
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(String::from)
                .collect(),
            _ => vec![],
        }
    }
    /// Nodes this wallet may use, unordered. "auto" is the whole pool; the other modes are one node.
    fn nodes_for(&self, m: &WalletMeta) -> Vec<String> {
        if m.connection == "integrated" {
            return vec![self.node.settings.api_url()];
        }
        if m.connection == "custom" && !m.custom_url.trim().is_empty() {
            return vec![m.custom_url.trim().trim_end_matches('/').to_string()];
        }
        self.settings.lock().unwrap().pool_nodes()
    }
    fn is_auto(m: &WalletMeta) -> bool {
        m.connection != "integrated" && !(m.connection == "custom" && !m.custom_url.trim().is_empty())
    }
    fn core_settings(&self, m: &WalletMeta) -> Result<Settings, String> {
        let s = self.settings.lock().unwrap().clone();
        Ok(Settings {
            dir: self.wallet_dir(&m.id)?,
            network: s.network(),
            nodes: self.nodes_for(m),
            listen_port: free_port(),
            // The bundled Tor always comes first. Arti is used only when the user picked it, or when the Tor files
            // are missing (checked at every open, so the bundled Tor is back as soon as its files are).
            tor: if s.tor == "arti" || !self.tor_bundle.present() {
                TorMode::Integrated
            } else {
                TorMode::Bundled(self.tor_bundle.clone())
            },
            bridges: self.bridge_lines(&s),
        })
    }
    fn list_wallets(&self) -> Vec<WalletMeta> {
        let mut v: Vec<WalletMeta> = std::fs::read_dir(self.wallets_dir())
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .filter(|e| orko_grin_core::wallet_exists(&e.path()))
                    .filter_map(|e| self.read_meta(&e.file_name().to_string_lossy()).ok())
                    .collect()
            })
            .unwrap_or_default();
        v.sort_by(|a, b| a.created.cmp(&b.created));
        v
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .map(|a| a.port())
        .unwrap_or(3415)
}

fn new_id() -> String {
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("w{t:x}")
}

/// Run `f` on a fresh OS thread and await it without blocking the async runtime.
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> Result<T, String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        let _ = tx.send(match r {
            Ok(r) => r.map_err(|e| friendly(&format!("{e:#}"))),
            Err(_) => Err("Beklenmeyen bir hata oluştu (ayrıntılar log dosyasında).".into()),
        });
    });
    rx.await.map_err(|_| "İşlem yarıda kaldı".to_string())?
}

/// Turn the most common grin errors into plain Turkish.
fn friendly(e: &str) -> String {
    let l = e.to_lowercase();
    if l.contains("not enough funds") {
        return "Yetersiz bakiye (ücret dahil). Onay bekleyen tutarlar henüz harcanamaz.".into();
    }
    if l.contains("wrong password") {
        return "Parola yanlış.".into();
    }
    if l.contains("recovery phrase is not valid") {
        return "Kurtarma ifadesi geçersiz. Kelimeleri ve sırasını kontrol et.".into();
    }
    if l.contains("cannot parse response") || l.contains("error decoding response") {
        return "Node'lardan okunabilir yanıt alınamadı (hepsi denendi). Birkaç dakika sonra yeniden dene ya da Node ayarları'ndan kendi node'unu ekle.".into();
    }
    if l.contains("get_tip") || (l.contains("node") && (l.contains("connect") || l.contains("request"))) {
        return "Node'a ulaşılamadı. Node panelinden bağlantıyı kontrol et.".into();
    }
    if l.contains("already exists") {
        return "Bu klasörde zaten bir cüzdan var.".into();
    }
    e.to_string()
}

fn qr_svg(text: &str) -> String {
    match qrcode::QrCode::with_error_correction_level(text, qrcode::EcLevel::L) {
        Ok(code) => code
            .render::<qrcode::render::svg::Color>()
            .min_dimensions(200, 200)
            .quiet_zone(true)
            .dark_color(qrcode::render::svg::Color("#0b1220"))
            .light_color(qrcode::render::svg::Color("#ffffff"))
            .build(),
        Err(_) => String::new(),
    }
}

/// Stop the integrated node cleanly, then restart the app (closes wallet, listener and tor).
fn graceful_restart(app: &tauri::AppHandle) {
    if let Some(st) = app.try_state::<Arc<AppState>>() {
        st.node.stop(true);
    }
    // Android: `restart()` only ends the process, nothing starts it again (the user was left on the home
    // screen after a network change). The page asks MainActivity to relaunch the app instead.
    #[cfg(target_os = "android")]
    {
        use tauri::Emitter;
        let _ = app.emit("restart-app", ());
    }
    #[cfg(not(target_os = "android"))]
    app.restart();
}

// ------------------------------------------------------------------ app / settings

#[derive(Serialize)]
struct Status {
    network: String,
    settings: AppSettings,
    /// Built-in nodes of this network (the user's own are in `settings.custom_nodes`).
    builtin_nodes: Vec<String>,
    wallets: Vec<WalletMeta>,
    open_wallet: Option<WalletMeta>,
    last_wallet: String,
    node_api: String,
    /// This build's version (Settings → About).
    version: &'static str,
}

#[tauri::command]
fn status(state: St<'_>) -> Status {
    let s = state.settings.lock().unwrap().clone();
    Status {
        network: s.network.clone(),
        builtin_nodes: builtin_nodes(s.network()),
        wallets: state.list_wallets(),
        open_wallet: state.open.read().unwrap().as_ref().map(|o| o.meta.clone()),
        last_wallet: s.last_wallet.get(&s.network).cloned().unwrap_or_default(),
        node_api: state.node.settings.api_url(),
        version: env!("CARGO_PKG_VERSION"),
        settings: s,
    }
}

/// Theme, language, auto lock, integrated-node options. Network, Tor and node list have their own commands.
#[tauri::command]
fn save_settings(state: St<'_>, theme: String, palette: Option<String>, price: Option<String>, price_source: Option<String>, update_check: Option<bool>, notify_payments: Option<bool>, notify_tor: Option<bool>, close_to_tray: Option<bool>, close_ask: Option<bool>, language: String, auto_lock_minutes: u32, node: serde_json::Value, send: serde_json::Value) -> Result<(), String> {
    {
        let mut s = state.settings.lock().unwrap();
        s.theme = theme;
        if let Some(p) = palette {
            s.palette = if p == "orko" { "orko".into() } else { "grin".into() };
        }
        if let Some(b) = update_check {
            s.update_check = b;
        }
        if let Some(p) = price_source {
            s.price_source = if ["coingecko", "cmc"].contains(&p.as_str()) { p } else { "orkoswap".into() };
        }
        if let Some(p) = price {
            s.price = if ["btc", "usdt"].contains(&p.as_str()) { p } else { "off".into() };
        }
        if let Some(b) = notify_payments {
            s.notify_payments = b;
        }
        if let Some(b) = notify_tor {
            s.notify_tor = b;
        }
        if let Some(b) = close_to_tray {
            s.close_to_tray = b;
        }
        if let Some(b) = close_ask {
            s.close_ask = b;
        }
        s.language = if ["auto", "tr", "en", "de", "fr", "ru", "zh"].contains(&language.as_str()) { language } else { "auto".into() };
        s.auto_lock_minutes = auto_lock_minutes.min(24 * 60);
        if let Ok(mut n) = serde_json::from_value::<NodeCfg>(node) {
            n.dir = std::mem::take(&mut s.node.dir); // set only by node_set_dir
            s.node = n;
        }
        if let Ok(mut v) = serde_json::from_value::<SendCfg>(send) {
            v.change_outputs = v.change_outputs.clamp(1, 8);
            v.ttl_blocks = v.ttl_blocks.min(100_000);
            v.retry_minutes = v.retry_minutes.clamp(1, 240);
            v.min_confirmations = v.min_confirmations.clamp(1, 10);
            if v.strategy != "all" {
                v.strategy = "smallest".into();
            }
            s.send = v;
        }
    }
    state.save_settings()
}

#[tauri::command]
fn switch_network(app: tauri::AppHandle, state: St<'_>, network: String) -> Result<(), String> {
    Network::parse(&network).map_err(|e| e.to_string())?;
    state.settings.lock().unwrap().network = network;
    state.save_settings()?;
    // Chain type is process global in grin: a network change needs a fresh process.
    graceful_restart(&app);
    Ok(())
}

/// "Repair": forget tor's saved state of every wallet (chosen entry relays, cached consensus) and restart
/// the app. Wallets, recovery phrases and balances are not touched. Users whose tor would not connect
/// report that a fresh start of the connection fixes it.
#[tauri::command]
async fn repair_restart(app: tauri::AppHandle, state: St<'_>) -> Result<(), String> {
    let open_w = state.open.read().unwrap().as_ref().map(|o| o.wallet.clone());
    let wallets_root = state.root.join("wallets");
    blocking(move || {
        if let Some(w) = &open_w {
            w.shutdown();
            if let Err(e) = w.wipe_tor_state() {
                orko_grin_core::tor::glog(log::Level::Warn, &format!("repair: open wallet: {e}"));
            }
        }
        // Every wallet of every network; the open one is already done and its folder is skipped below
        // only by failing quietly, as tor is no longer running there.
        for net in std::fs::read_dir(&wallets_root).into_iter().flatten().flatten() {
            for w in std::fs::read_dir(net.path()).into_iter().flatten().flatten() {
                if let Err(e) = orko_grin_core::wipe_tor_state_in(&w.path()) {
                    orko_grin_core::tor::glog(log::Level::Warn, &format!("repair: {e}"));
                }
            }
        }
        Ok(())
    })
    .await?;
    graceful_restart(&app);
    Ok(())
}

// ------------------------------------------------------------------ wallets

async fn open_with(
    state: Arc<AppState>,
    meta: WalletMeta,
    password: String,
    mode: OpenMode,
) -> Result<Option<Vec<String>>, String> {
    if state.open.read().unwrap().is_some() {
        return Err("Önce açık cüzdanı kapat.".into());
    }
    let mut settings = state.core_settings(&meta)?;
    let auto = AppState::is_auto(&meta);
    let cached: Vec<orko_grin_core::remote::NodeProbe> = state.probes.lock().unwrap().clone();
    let preferred: Option<String> = {
        let s = state.settings.lock().unwrap();
        s.preferred_node.get(&s.network).cloned()
    };
    let st = state.clone();
    orko_grin_core::reset_scan_progress();
    blocking(move || {
        // Pool nodes: healthy and fastest first, so the wallet starts on the best one.
        if auto && settings.nodes.len() > 1 {
            let known = settings.nodes.iter().all(|u| cached.iter().any(|p| &p.url == u));
            let want = preferred.clone();
            settings.nodes = if known {
                orko_grin_core::remote::order_from_probes(&settings.nodes, &cached)
            } else {
                orko_grin_core::remote::order_by_health(&settings.nodes)
            };
            // The node the user picked goes first, whatever the health order says.
            if let Some(p) = want {
                if let Some(pos) = settings.nodes.iter().position(|u| u == &p) {
                    let u = settings.nodes.remove(pos);
                    settings.nodes.insert(0, u);
                }
            }
        }
        let (mut w, words) = match mode {
            OpenMode::Unlock => (Wallet::open(settings, &password)?, None),
            OpenMode::Create(n) => {
                let (w, phrase) = Wallet::create(settings, &password, None, n)?;
                (w, Some(phrase.split_whitespace().map(String::from).collect()))
            }
            // No scan here: the wallet opens at once and `start_scan` runs it in the background.
            OpenMode::Restore(words) => {
                let (w, _) = Wallet::create(settings, &password, Some(&words), 24)?;
                (w, None)
            }
        };
        w.set_tor_off(st.settings.lock().unwrap().tor_off);
        // The wallet itself is ready here: a Tor problem must not keep it closed (Slatepack works without Tor,
        // and the Tor card shows the state and can start it again).
        if let Err(e) = w.start_listener() {
            log::error!("Tor listener did not start: {e}");
        }
        *st.tor_ready_at.lock().unwrap() = None;
        {
            let mut s = st.settings.lock().unwrap();
            let net = s.network.clone();
            s.last_wallet.insert(net, meta.id.clone());
        }
        let _ = st.save_settings();
        let ow = Arc::new(OpenWallet { meta, wallet: Arc::new(w) });
        *st.open.write().unwrap() = Some(ow.clone());
        reach_watcher(st.clone(), ow);
        Ok(words)
    })
    .await
}

enum OpenMode {
    Unlock,
    Create(usize),
    Restore(String),
}

/// Run a chain scan of the open wallet on a background thread. Recorded in the wallet's meta
/// first, so a scan cut short by closing the app resumes on the next open.
fn start_scan(state: &Arc<AppState>, start: u64, delete: bool) -> Result<(), String> {
    let o = state.open()?;
    {
        let mut sc = state.scan.lock().unwrap();
        if sc.active {
            return Err("Zaten bir tarama sürüyor.".into());
        }
        *sc = ScanState { active: true, ..Default::default() };
    }
    let mut meta = state.read_meta(&o.meta.id)?;
    meta.scan_pending = Some((start, delete));
    state.write_meta(&meta)?;
    orko_grin_core::reset_scan_progress();
    let st = state.clone();
    std::thread::spawn(move || {
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| o.wallet.scan_from(start, delete)));
        let error = match r {
            Ok(Ok(())) => {
                if let Ok(mut m) = st.read_meta(&o.meta.id) {
                    m.scan_pending = None;
                    let _ = st.write_meta(&m);
                }
                String::new()
            }
            Ok(Err(e)) => friendly(&format!("{e:#}")),
            Err(_) => "Tarama beklenmedik şekilde durdu (ayrıntılar log dosyasında).".into(),
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        *st.scan.lock().unwrap() = ScanState { active: false, error, finished_at: now };
    });
    Ok(())
}

/// "all" = from the first block, "never" = no scan, "YYYY" = from the start of that year.
fn scan_start(state: &AppState, since: &str) -> Option<u64> {
    match since {
        "never" => None,
        "all" | "" => Some(1),
        y => {
            let year: i64 = y.parse().ok()?;
            // Unix time of Jan 1st of `year` (00:00 UTC), no leap-second fuss needed here.
            let days = (1970..year).map(|yy| if (yy % 4 == 0 && yy % 100 != 0) || yy % 400 == 0 { 366 } else { 365 }).sum::<i64>();
            let net = state.settings.lock().unwrap().network();
            if net == orko_grin_core::Network::Mainnet {
                return Some(orko_grin_core::start_height_for(net, days * 86_400));
            }
            // Other networks: count back from the open wallet's chain height (one block a minute) with a
            // month of margin, as for mainnet. No open wallet: from the start.
            let tip = state.open().ok().and_then(|o| o.wallet.balance_with(10, false).ok()).map(|(_, i)| i.last_confirmed_height).unwrap_or(0);
            let back = (now_secs() as i64 - days * 86_400).max(0) / 60 + 30 * 24 * 60;
            Some((tip as i64 - back).max(1) as u64)
        }
    }
}

#[derive(Serialize)]
struct ScanDto {
    active: bool,
    progress: i32,
    error: String,
    finished_at: u64,
}

#[tauri::command]
fn scan_status(state: St<'_>) -> ScanDto {
    let s = state.scan.lock().unwrap().clone();
    ScanDto { active: s.active, progress: orko_grin_core::scan_progress(), error: s.error, finished_at: s.finished_at }
}

fn check_password(p: &str) -> Result<(), String> {
    if p.chars().count() < 4 {
        return Err("Parola en az 4 karakter olmalı.".into());
    }
    Ok(())
}

fn new_meta(name: &str, connection: &str) -> WalletMeta {
    WalletMeta {
        id: new_id(),
        name: if name.trim().is_empty() { "Cüzdan".into() } else { name.trim().chars().take(40).collect() },
        created: chrono_now(),
        connection: if connection == "integrated" { "integrated".into() } else { "auto".into() },
        ..Default::default()
    }
}

fn chrono_now() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    secs.to_string()
}

/// Remove a half-made wallet folder after a failed create/restore/import.
fn discard(state: &AppState, id: &str) {
    if let Ok(dir) = state.wallet_dir(id) {
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[tauri::command]
async fn wallet_create(state: St<'_>, name: String, password: String, connection: String, words: Option<usize>) -> Result<Vec<String>, String> {
    check_password(&password)?;
    let meta = new_meta(&name, &connection);
    state.write_meta(&meta)?;
    let id = meta.id.clone();
    match open_with(state.inner().clone(), meta, password, OpenMode::Create(if words == Some(12) { 12 } else { 24 })).await {
        Ok(w) => Ok(w.unwrap_or_default()),
        Err(e) => {
            discard(&state, &id);
            Err(e)
        }
    }
}

#[tauri::command]
async fn wallet_restore(state: St<'_>, name: String, password: String, words: String, connection: String, since: String) -> Result<(), String> {
    check_password(&password)?;
    let words = words.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
    let n = words.split(' ').filter(|w| !w.is_empty()).count();
    if ![12, 15, 18, 21, 24].contains(&n) {
        return Err(format!("Kurtarma ifadesi 12-24 kelime olmalı, {n} kelime girildi."));
    }
    let meta = new_meta(&name, &connection);
    state.write_meta(&meta)?;
    let id = meta.id.clone();
    open_with(state.inner().clone(), meta, password, OpenMode::Restore(words)).await.map_err(|e| {
        discard(&state, &id);
        e
    })?;
    // The phrase was just typed in: it is backed up, no reminder.
    state.settings.lock().unwrap().backup_ok.push(id.clone());
    let _ = state.save_settings();
    if let Some(start) = scan_start(&state, &since) {
        start_scan(state.inner(), start, false)?;
    }
    Ok(())
}

fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let target = to.join(e.file_name());
        if e.file_type()?.is_dir() {
            copy_dir(&e.path(), &target)?;
        } else {
            std::fs::copy(e.path(), target)?;
        }
    }
    Ok(())
}

/// Import an existing grin-wallet / Grim wallet folder (the one with `wallet_data`, or
/// `wallet_data` itself). The original is copied, never moved.
#[tauri::command]
async fn wallet_import(state: St<'_>, name: String, path: String, password: String, connection: String) -> Result<(), String> {
    let src = PathBuf::from(path.trim().trim_matches('"'));
    let data = if src.join("wallet.seed").exists() { src.clone() } else { src.join("wallet_data") };
    if !data.join("wallet.seed").exists() {
        return Err("Bu klasörde bir Grin cüzdanı bulunamadı (wallet_data\\wallet.seed yok).".into());
    }
    let meta = new_meta(&name, &connection);
    let dest = state.wallet_dir(&meta.id)?;
    copy_dir(&data, &dest.join("wallet_data")).map_err(|e| format!("Kopyalanamadı: {e}"))?;
    state.write_meta(&meta)?;
    let id = meta.id.clone();
    open_with(state.inner().clone(), meta, password, OpenMode::Unlock).await.map(|_| ()).map_err(|e| {
        discard(&state, &id);
        e
    })
}

#[tauri::command]
async fn wallet_open(state: St<'_>, id: String, password: String) -> Result<(), String> {
    state.throttle()?;
    let meta = state.read_meta(&id)?;
    let pending = meta.scan_pending;
    state.attempt(open_with(state.inner().clone(), meta, password, OpenMode::Unlock).await)?;
    // A scan the last session did not finish.
    if let Some((start, delete)) = pending {
        start_scan(state.inner(), start, delete)?;
    }
    Ok(())
}

/// Close the open wallet and go back to the wallet list. The Foreign API server and Tor are
/// stopped inside the process; only grin-wallet's integrated Arti listener, or a chain scan that
/// is still running, cannot be stopped, and then the app restarts instead. Returns true if it did.
#[tauri::command]
async fn wallet_close(app: tauri::AppHandle, state: St<'_>) -> Result<bool, String> {
    if state.scan.lock().unwrap().active {
        graceful_restart(&app);
        return Ok(true);
    }
    if state.jobs_active.load(std::sync::atomic::Ordering::SeqCst) > 0 {
        // Waiting payments stop here (their transactions stay pending and can be cancelled later).
        state.jobs_stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let st = state.inner().clone();
        let stopped = blocking(move || {
            for _ in 0..40 {
                if st.jobs_active.load(std::sync::atomic::Ordering::SeqCst) == 0 {
                    return Ok(true);
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Ok(false)
        })
        .await?;
        if !stopped {
            graceful_restart(&app);
            return Ok(true);
        }
        state.jobs_stop.store(false, std::sync::atomic::Ordering::SeqCst);
    }
    state.jobs.lock().unwrap().clear();
    let Some(o) = state.open.write().unwrap().take() else { return Ok(false) };
    let w = o.wallet.clone();
    drop(o);
    let stopped = blocking(move || Ok(w.shutdown())).await?;
    if !stopped {
        graceful_restart(&app);
        return Ok(true);
    }
    state.locked.store(false, std::sync::atomic::Ordering::SeqCst);
    state.reachable.store(false, std::sync::atomic::Ordering::Relaxed);
    state.elsewhere_at.store(0, std::sync::atomic::Ordering::Relaxed);
    *state.tor_ready_at.lock().unwrap() = None;
    *state.scan.lock().unwrap() = ScanState::default();
    orko_grin_core::reset_scan_progress();
    Ok(false)
}

/// Before the app quits for good (Android: "Close wallet" in the notification): stop waiting payments,
/// shut the wallet (Foreign API, Tor) and the integrated node down cleanly. Never restarts; the caller ends
/// the process afterwards. Waits at most a few seconds for each part.
#[tauri::command]
async fn app_shutdown(state: St<'_>) -> Result<(), String> {
    state.jobs_stop.store(true, std::sync::atomic::Ordering::SeqCst);
    let st = state.inner().clone();
    blocking(move || {
        for _ in 0..30 {
            if st.jobs_active.load(std::sync::atomic::Ordering::SeqCst) == 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let open = st.open.write().unwrap().take();
        if let Some(o) = open {
            let w = o.wallet.clone();
            drop(o);
            let _ = w.shutdown();
        }
        st.node.stop(true);
        Ok(())
    })
    .await
}

#[tauri::command]
fn win_min(w: tauri::WebviewWindow) {
    #[cfg(desktop)]
    let _ = w.minimize();
    #[cfg(not(desktop))]
    let _ = &w;
}
#[tauri::command]
fn win_max(w: tauri::WebviewWindow) {
    #[cfg(desktop)]
    {
        if w.is_maximized().unwrap_or(false) {
            let _ = w.unmaximize();
        } else {
            let _ = w.maximize();
        }
    }
    #[cfg(not(desktop))]
    let _ = &w;
}
#[tauri::command]
fn win_drag(w: tauri::WebviewWindow) {
    #[cfg(desktop)]
    let _ = w.start_dragging();
    #[cfg(not(desktop))]
    let _ = &w;
}
#[tauri::command]
fn win_close(app: tauri::AppHandle) {
    if !on_close_request(&app) {
        app.exit(0); // RunEvent::Exit stops the integrated node cleanly
    }
}

/// The answer of the "close or minimize" dialog. `remember` stops it from asking again.
#[tauri::command]
fn close_choice(app: tauri::AppHandle, state: St<'_>, choice: String, remember: bool) {
    if remember {
        {
            let mut s = state.settings.lock().unwrap();
            s.close_ask = false;
            s.close_to_tray = choice != "quit";
        }
        let _ = state.save_settings();
    }
    if choice == "quit" {
        app.exit(0);
    } else {
        hide_window(&app);
    }
}
#[tauri::command]
fn wallet_update(state: St<'_>, id: String, name: String, connection: String, custom_url: String) -> Result<bool, String> {
    let mut m = state.read_meta(&id)?;
    let connection = match connection.as_str() {
        "integrated" => "integrated",
        "custom" => "custom",
        _ => "auto",
    };
    let custom_url = custom_url.trim().trim_end_matches('/').to_string();
    if connection == "custom" && !is_http_url(&custom_url) {
        return Err("Node adresi http:// ya da https:// ile başlamalı.".into());
    }
    let was_auto = m.connection != "integrated" && m.connection != "custom";
    let reconnect = m.connection != connection && !(was_auto && connection == "auto")
        || (connection == "custom" && m.custom_url != custom_url);
    m.name = if name.trim().is_empty() { m.name } else { name.trim().chars().take(40).collect() };
    m.connection = connection.into();
    m.custom_url = custom_url;
    state.write_meta(&m)?;
    let mut open = state.open.write().unwrap();
    if let Some(o) = open.as_ref().filter(|o| o.meta.id == id) {
        *open = Some(Arc::new(OpenWallet { meta: m, wallet: o.wallet.clone() }));
    }
    // A new node connection takes effect when the wallet is opened again.
    Ok(reconnect)
}

/// Is `password` the open wallet's password? Used to unlock a locked screen (the wallet itself
/// keeps running while the screen is locked, so payments still arrive).
#[tauri::command]
async fn verify_password(state: St<'_>, password: String) -> Result<(), String> {
    state.throttle()?;
    let w = state.open.read().unwrap().as_ref().map(|o| o.wallet.clone()).ok_or("Açık cüzdan yok.")?;
    let r = blocking(move || w.recovery_phrase(&password).map(|_| ())).await;
    state.attempt(r)?;
    state.locked.store(false, std::sync::atomic::Ordering::SeqCst);
    Ok(())
}

/// Lock the screen: from now on wallet commands refuse until `verify_password` succeeds.
#[tauri::command]
fn set_locked(state: St<'_>) {
    if state.open.read().unwrap().is_some() {
        state.locked.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Keep the window out of screenshots and screen recordings while secrets are on screen.
#[tauri::command]
fn set_protected(window: tauri::WebviewWindow, on: bool) {
    let _ = window.set_content_protected(on);
}

// ------------------------------------------------------------------ recoverable delete
// Deleting a wallet keeps its encrypted seed and name in <data>/trash/<network>/<id> for 30 days, so a
// mistake can be undone from the wallet list. Only the small seed and meta files are kept (the chain
// data is rebuilt by a scan), and the copy must succeed before anything is removed.
const TRASH_DAYS: u64 = 30;

fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn trash_wallet(root: &Path, net: &str, id: &str, dir: &Path) -> Result<(), String> {
    let seed = dir.join("wallet_data").join("wallet.seed");
    if !seed.exists() {
        return Ok(()); // nothing worth keeping
    }
    let t = root.join("trash").join(net).join(id);
    let _ = std::fs::remove_dir_all(&t);
    std::fs::create_dir_all(t.join("wallet_data")).map_err(|e| e.to_string())?;
    std::fs::copy(&seed, t.join("wallet_data").join("wallet.seed")).map_err(|e| format!("Cüzdanın anahtar dosyası yedeklenemedi, silme iptal edildi ({e})."))?;
    let _ = std::fs::copy(dir.join("meta.json"), t.join("meta.json"));
    std::fs::write(t.join("deleted_at"), now_secs().to_string()).map_err(|e| e.to_string())
}

fn trash_deleted_at(p: &Path) -> u64 {
    std::fs::read_to_string(p.join("deleted_at")).ok().and_then(|t| t.trim().parse().ok()).unwrap_or(0)
}

/// Remove trash entries older than TRASH_DAYS (run at start).
fn trash_purge_old(root: &Path) {
    let limit = TRASH_DAYS * 86400;
    let Ok(nets) = std::fs::read_dir(root.join("trash")) else { return };
    for n in nets.filter_map(|e| e.ok()) {
        let Ok(items) = std::fs::read_dir(n.path()) else { continue };
        for it in items.filter_map(|e| e.ok()) {
            if now_secs().saturating_sub(trash_deleted_at(&it.path())) > limit {
                let _ = std::fs::remove_dir_all(it.path());
            }
        }
    }
}

#[tauri::command]
fn trash_list(state: St<'_>) -> Vec<serde_json::Value> {
    let net = state.net();
    let mut v: Vec<(u64, serde_json::Value)> = std::fs::read_dir(state.root.join("trash").join(&net))
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter(|e| e.path().join("wallet_data").join("wallet.seed").exists())
                .map(|e| {
                    let p = e.path();
                    let meta: WalletMeta = std::fs::read_to_string(p.join("meta.json"))
                        .ok()
                        .and_then(|t| serde_json::from_str(&t).ok())
                        .unwrap_or_default();
                    let at = trash_deleted_at(&p);
                    let left = (TRASH_DAYS * 86400).saturating_sub(now_secs().saturating_sub(at)) / 86400;
                    let name = if meta.name.is_empty() { e.file_name().to_string_lossy().into_owned() } else { meta.name };
                    (at, serde_json::json!({ "id": e.file_name().to_string_lossy(), "name": name, "deleted_at": at, "days_left": left }))
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort_by(|a, b| b.0.cmp(&a.0));
    v.into_iter().map(|x| x.1).collect()
}

#[tauri::command]
fn trash_restore(state: St<'_>, id: String) -> Result<(), String> {
    let t = state.root.join("trash").join(state.net()).join(&id);
    let dir = state.wallet_dir(&id)?; // also validates the id
    let seed = t.join("wallet_data").join("wallet.seed");
    if !seed.exists() {
        return Err("Silinen cüzdan bulunamadı.".into());
    }
    if dir.join("wallet_data").join("wallet.seed").exists() {
        return Err("Bu cüzdan zaten listede.".into());
    }
    std::fs::create_dir_all(dir.join("wallet_data")).map_err(|e| e.to_string())?;
    std::fs::copy(&seed, dir.join("wallet_data").join("wallet.seed")).map_err(|e| e.to_string())?;
    let _ = std::fs::copy(t.join("meta.json"), dir.join("meta.json"));
    // The balance is found again by a chain scan when the wallet is opened.
    let mut m = state.read_meta(&id)?;
    if m.name.is_empty() {
        m.name = id.clone();
    }
    m.scan_pending = Some((0, false));
    state.write_meta(&m)?;
    let _ = std::fs::remove_dir_all(&t);
    Ok(())
}

#[tauri::command]
fn trash_purge(state: St<'_>, id: String) -> Result<(), String> {
    state.wallet_dir(&id)?; // validates the id
    let _ = std::fs::remove_dir_all(state.root.join("trash").join(state.net()).join(&id));
    Ok(())
}

/// Delete the open wallet after checking its password. Returns true if the app had to restart
/// (only when the wallet cannot be closed inside the process; the folder is then removed on start).
/// Remove a wallet that is NOT open, straight from the wallet list. No password is asked (it may be
/// forgotten); the screen asks the user to type the wallet name instead. The money is only recoverable
/// with the recovery phrase afterwards.
#[tauri::command]
async fn wallet_remove(state: St<'_>, id: String) -> Result<(), String> {
    if state.open.read().unwrap().as_ref().is_some_and(|o| o.meta.id == id) {
        return Err("Açık cüzdan silinemez. Önce çıkış yap.".into());
    }
    let dir = state.wallet_dir(&id)?;
    if !dir.exists() {
        return Err("Cüzdan bulunamadı.".into());
    }
    trash_wallet(&state.root, &state.net(), &id, &dir)?;
    {
        let mut s = state.settings.lock().unwrap();
        let net = s.network.clone();
        if s.last_wallet.get(&net) == Some(&id) {
            s.last_wallet.remove(&net);
        }
    }
    // A wallet that was just closed can hold its database files for a few seconds (Tor and background
    // threads are still winding down). The seed goes first: without it the wallet is gone for good and
    // no longer listed. The rest is removed right away when possible, otherwise on the next start.
    let d = dir.clone();
    let all_gone = blocking(move || {
        let seed = d.join("wallet_data").join("wallet.seed");
        for _ in 0..25 {
            let _ = std::fs::remove_file(&seed);
            if !seed.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        if seed.exists() {
            anyhow::bail!("Cüzdan dosyaları hâlâ kullanımda; birkaç saniye sonra tekrar dene.");
        }
        for _ in 0..15 {
            if std::fs::remove_dir_all(&d).is_ok() || !d.exists() {
                return Ok(true);
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        Ok(false)
    })
    .await?;
    if !all_gone {
        state.settings.lock().unwrap().pending_delete.push(dir.to_string_lossy().into_owned());
    }
    state.save_settings()?;
    Ok(())
}

#[tauri::command]
async fn wallet_delete(app: tauri::AppHandle, state: St<'_>, password: String) -> Result<bool, String> {
    state.throttle()?;
    let o = state.open()?;
    let id = o.meta.id.clone();
    let w = o.wallet.clone();
    drop(o);
    let r = blocking({
        let w = w.clone();
        move || w.recovery_phrase(&password).map(|_| ())
    })
    .await;
    state.attempt(r)?;
    let dir = state.wallet_dir(&id)?;
    trash_wallet(&state.root, &state.net(), &id, &dir)?;
    {
        let mut s = state.settings.lock().unwrap();
        let net = s.network.clone();
        s.last_wallet.remove(&net);
    }
    let restarted = wallet_close(app.clone(), state.clone()).await?;
    if restarted {
        state.settings.lock().unwrap().pending_delete.push(dir.to_string_lossy().into_owned());
        state.save_settings()?;
        return Ok(true);
    }
    drop(w);
    for _ in 0..10 {
        if std::fs::remove_dir_all(&dir).is_ok() || !dir.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    state.save_settings()?;
    Ok(false)
}
#[tauri::command]
async fn change_password(state: St<'_>, old: String, new: String) -> Result<(), String> {
    check_password(&new)?;
    state.throttle()?;
    let w = state.wallet()?;
    let r = blocking(move || w.change_password(&old, &new)).await;
    state.attempt(r)
}

#[tauri::command]
async fn show_phrase(state: St<'_>, password: String) -> Result<Vec<String>, String> {
    state.throttle()?;
    let w = state.wallet()?;
    let r = blocking(move || Ok(w.recovery_phrase(&password)?.split_whitespace().map(String::from).collect())).await;
    state.attempt(r)
}

// ------------------------------------------------------------------ accounts

#[derive(Serialize)]
struct AccountDto {
    label: String,
    path: String,
    active: bool,
    hidden: bool,
}

#[tauri::command]
async fn accounts(state: St<'_>) -> Result<Vec<AccountDto>, String> {
    let o = state.open()?;
    let hidden = state.read_meta(&o.meta.id).map(|m| m.hidden_accounts).unwrap_or_default();
    let w = o.wallet.clone();
    blocking(move || {
        Ok(w.accounts()?
            .into_iter()
            .map(|(label, path, active)| AccountDto { hidden: !active && hidden.contains(&label), label, path, active })
            .collect())
    })
    .await
}

/// Remove an account from the list (hide = true) or show it again. The active account and "default"
/// cannot be hidden; nothing is deleted.
#[tauri::command]
fn account_hide(state: St<'_>, label: String, hide: bool) -> Result<(), String> {
    let o = state.open()?;
    if hide && label == "default" {
        return Err("Ana hesap listeden kaldırılamaz.".into());
    }
    let mut meta = state.read_meta(&o.meta.id)?;
    meta.hidden_accounts.retain(|l| l != &label);
    if hide {
        meta.hidden_accounts.push(label);
    }
    state.write_meta(&meta)
}

#[tauri::command]
async fn account_create(state: St<'_>, label: String) -> Result<(), String> {
    let w = state.wallet()?;
    blocking(move || w.create_account(&label)).await
}

#[tauri::command]
async fn account_set(state: St<'_>, label: String) -> Result<(), String> {
    let w = state.wallet()?;
    *state.tor_ready_at.lock().unwrap() = None;
    blocking(move || w.set_account(&label)).await
}

// ------------------------------------------------------------------ overview / txs

#[derive(Serialize)]
struct Overview {
    name: String,
    account: String,
    address: String,
    onion: String,
    spendable: String,
    awaiting: String,
    immature: String,
    locked: String,
    total: String,
    height: u64,
    node_ok: bool,
    min_confirmations: u64,
    /// The node the wallet is using right now, and how often it had to switch.
    node_in_use: String,
    node_failovers: usize,
    connection: String,
    /// See `AppState::elsewhere_at`.
    elsewhere_at: u64,
}

#[tauri::command]
async fn overview(state: St<'_>, fast: Option<bool>) -> Result<Overview, String> {
    let fast = fast.unwrap_or(false);
    let o = state.open()?;
    let elsewhere_at = state.elsewhere_at.load(std::sync::atomic::Ordering::Relaxed);
    let min_conf = state.settings.lock().unwrap().send.min_confirmations.clamp(1, 10);
    blocking(move || {
        let w = &o.wallet;
        let (sp, onion) = w.address()?;
        // `fast`: from the wallet's own records, no node round trip (instant); the full one asks the node.
        let (fresh, i) = if fast { w.balance_with(min_conf, false)? } else { w.balance(min_conf)? };
        let account = w.accounts()?.into_iter().find(|a| a.2).map(|a| a.0).unwrap_or_default();
        Ok(Overview {
            name: o.meta.name.clone(),
            account,
            address: sp,
            onion,
            spendable: amount_to_hr_string(i.amount_currently_spendable, true),
            awaiting: amount_to_hr_string(i.amount_awaiting_confirmation + i.amount_awaiting_finalization, true),
            immature: amount_to_hr_string(i.amount_immature, true),
            locked: amount_to_hr_string(i.amount_locked, true),
            total: amount_to_hr_string(i.total, true),
            height: i.last_confirmed_height,
            node_ok: fresh,
            min_confirmations: min_conf,
            node_in_use: w.node_in_use(),
            node_failovers: w.node_failovers(),
            connection: o.meta.connection.clone(),
            elsewhere_at,
        })
    })
    .await
}

#[derive(Serialize)]
struct TxDto {
    id: u32,
    kind: String,
    amount: String,
    incoming: bool,
    fee: String,
    confirmed: bool,
    cancelled: bool,
    /// Both sides signed (slate state S3/I3) or confirmed: only waiting for the chain.
    finalized: bool,
    time: i64,
    confirmed_time: i64,
    slate_id: String,
    kernel: String,
    has_proof: bool,
    has_stored_tx: bool,
    inputs: usize,
    outputs: usize,
    ttl_height: u64,
    /// "SpentElsewhere" entries only: the outputs were already spent the first time this wallet was
    /// checked, so the time shown is when that was noticed, not when they were spent.
    early: bool,
}

fn tx_dto(t: orko_grin_core::TxLogEntry) -> TxDto {
    let kind = format!("{:?}", t.tx_type);
    let incoming = t.amount_credited >= t.amount_debited;
    let fee = t.fee.map(|f| f.fee()).unwrap_or(0);
    let net = if incoming {
        t.amount_credited - t.amount_debited
    } else {
        (t.amount_debited - t.amount_credited).saturating_sub(fee)
    };
    TxDto {
        id: t.id,
        cancelled: kind.contains("Cancelled"),
        amount: amount_to_hr_string(net, true),
        incoming,
        fee: if fee > 0 { amount_to_hr_string(fee, true) } else { String::new() },
        confirmed: t.confirmed,
        finalized: t.confirmed
            || matches!(t.tx_slate_state, Some(SlateState::Standard3) | Some(SlateState::Invoice3)),
        time: t.creation_ts.timestamp(),
        confirmed_time: t.confirmation_ts.map(|c| c.timestamp()).unwrap_or(0),
        slate_id: t.tx_slate_id.map(|u| u.to_string()).unwrap_or_default(),
        kernel: t
            .kernel_excess
            .map(|k| k.0.iter().map(|b| format!("{b:02x}")).collect())
            .unwrap_or_default(),
        has_proof: t.payment_proof.is_some(),
        has_stored_tx: t.stored_tx.is_some(),
        inputs: t.num_inputs,
        outputs: t.num_outputs,
        ttl_height: t.ttl_cutoff_height.unwrap_or(0),
        kind,
        early: false,
    }
}

// ------------------------------------------------------------------ spent on another device
// Grin keeps a payment's history only on the device that made it. When the same wallet (recovery phrase)
// runs on two devices, the other device's payments show up here only as outputs that are suddenly spent.
// Those are listed as "spent on another device" entries: outputs noticed in the same check form one entry,
// dated when they were noticed. The first-seen times are kept in <wallet>/spent_elsewhere.json.

#[derive(Serialize, Deserialize, Default)]
struct ElsewhereLog {
    /// Output commitment -> (unix time it was first seen spent, already spent at the very first check).
    seen: BTreeMap<String, (u64, bool)>,
    /// Wallet height at the last check: a spend found later happened after it.
    checked_height: u64,
}

fn elsewhere_entries(state: &Arc<AppState>, o: &OpenWallet) -> Vec<TxDto> {
    let Ok(spends) = o.wallet.spent_elsewhere() else { return Vec::new() };
    let Ok(dir) = state.wallet_dir(&o.meta.id) else { return Vec::new() };
    let path = dir.join("spent_elsewhere.json");
    let first_check = !path.exists();
    let mut log: ElsewhereLog =
        std::fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    // While a scan runs, outputs come and go; nothing is recorded until it is over.
    let scanning = state.scan.lock().unwrap().active;
    let height = o.wallet.balance_with(10, false).map(|(_, i)| i.last_confirmed_height).unwrap_or(0);
    let now = now_secs();
    let mut fresh = false;
    let mut changed = false;
    for sp in &spends {
        if !log.seen.contains_key(&sp.commit) && !scanning {
            log.seen.insert(sp.commit.clone(), (now, first_check));
            fresh |= !first_check;
            changed = true;
        }
    }
    let previous_height = log.checked_height;
    if !scanning && height > 0 && height != log.checked_height {
        log.checked_height = height;
        changed = true;
    }
    if changed {
        if let Ok(b) = serde_json::to_vec(&log) {
            let _ = std::fs::write(&path, b);
        }
    }
    if fresh {
        state.elsewhere_at.store(now, std::sync::atomic::Ordering::Relaxed);
        // The other device's payment usually left change that belongs to this wallet too, and only a
        // chain scan can find it. Scan the blocks since the last check (with an hour of margin).
        if previous_height > 0 {
            let _ = start_scan(state, previous_height.saturating_sub(60).max(1), false);
        }
    }
    let mut groups: BTreeMap<(u64, bool), (u64, usize)> = BTreeMap::new();
    for sp in &spends {
        let key = log.seen.get(&sp.commit).copied().unwrap_or((now, false));
        let g = groups.entry(key).or_default();
        g.0 = g.0.saturating_add(sp.value);
        g.1 += 1;
    }
    groups
        .into_iter()
        .rev()
        .enumerate()
        .map(|(i, ((time, early), (value, count)))| TxDto {
            id: u32::MAX - i as u32,
            kind: "SpentElsewhere".into(),
            amount: amount_to_hr_string(value, true),
            incoming: false,
            fee: String::new(),
            confirmed: true,
            cancelled: false,
            finalized: true,
            time: time as i64,
            confirmed_time: 0,
            slate_id: String::new(),
            kernel: String::new(),
            has_proof: false,
            has_stored_tx: false,
            inputs: count,
            outputs: 0,
            ttl_height: 0,
            early,
        })
        .collect()
}

#[tauri::command]
async fn transactions(state: St<'_>) -> Result<Vec<TxDto>, String> {
    let o = state.open()?;
    let st = state.inner().clone();
    blocking(move || {
        let mut out: Vec<TxDto> = o.wallet.transactions(false)?.into_iter().map(tx_dto).collect();
        out.reverse(); // newest first
        // Entries for money spent on another device go in by date (newest first as well).
        for e in elsewhere_entries(&st, &o) {
            let at = out.iter().position(|x| x.time < e.time).unwrap_or(out.len());
            out.insert(at, e);
        }
        Ok(out)
    })
    .await
}

#[tauri::command]
async fn payment_proof(state: St<'_>, slate_id: String) -> Result<String, String> {
    let w = state.wallet()?;
    blocking(move || w.payment_proof(&slate_id)).await
}

#[tauri::command]
async fn repost(state: St<'_>, slate_id: String) -> Result<(), String> {
    let w = state.wallet()?;
    blocking(move || w.repost(&slate_id)).await
}

/// Slatepack texts of unfinished transactions are kept next to the wallet so a closed dialog is not the
/// end of the exchange: the transaction can be opened again from the list. They hold no secrets (a
/// slatepack is meant to be handed to the other side), and are removed when the transaction is cancelled.
fn slatepack_file(state: &AppState, wallet_id: &str, slate_id: &str) -> Option<PathBuf> {
    if slate_id.is_empty() || !slate_id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return None;
    }
    Some(state.wallet_dir(wallet_id).ok()?.join("slatepacks").join(format!("{slate_id}.txt")))
}
fn save_slatepack(state: &AppState, wallet_id: &str, slate_id: &str, text: &str) {
    if let Some(p) = slatepack_file(state, wallet_id, slate_id) {
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(p, text);
    }
}

#[derive(Serialize)]
struct SavedSlatepack {
    message: String,
    qr: String,
}

/// The Slatepack text saved for an unfinished transaction, if there is one.
#[tauri::command]
fn saved_slatepack(state: St<'_>, slate_id: String) -> Result<Option<SavedSlatepack>, String> {
    let o = state.open()?;
    let Some(p) = slatepack_file(&state, &o.meta.id, &slate_id) else { return Ok(None) };
    Ok(std::fs::read_to_string(p).ok().filter(|m| !m.trim().is_empty()).map(|m| SavedSlatepack { qr: qr_svg(&m), message: m }))
}

#[tauri::command]
async fn cancel_tx(state: St<'_>, slate_id: String) -> Result<(), String> {
    if let Ok(o) = state.open() {
        if let Some(p) = slatepack_file(&state, &o.meta.id, &slate_id) {
            let _ = std::fs::remove_file(p);
        }
    }
    set_job(&state, &slate_id, |j| {
        if j.state == "retrying" {
            j.state = "cancelled".into();
        }
    });
    let w = state.wallet()?;
    blocking(move || w.cancel(&slate_id)).await
}

/// Repair: rescan in the background from `since` ("all" or a year), dropping what the chain does
/// not know (grin-wallet `scan -d`).
#[tauri::command]
fn rescan(state: St<'_>, since: String) -> Result<(), String> {
    let start = scan_start(&state, &since).unwrap_or(1);
    start_scan(state.inner(), start, true)
}

// ------------------------------------------------------------------ tor

#[derive(Serialize)]
struct TorDto {
    /// "off" | "starting" | "ready" | "failed"
    state: String,
    /// "Slatepack only" mode is on (Tor switched off on purpose).
    slatepack_only: bool,
    percent: u8,
    message: String,
    /// Seconds since tor became ready (the onion is findable ~2 min later).
    ready_for: u64,
    engine: String,
    bridges: String,
    /// Whole progress 0..100: Tor connecting 0-35, address spreading 35-90 (estimated), then a real
    /// reachability test; 100 only after that test passed.
    overall: u8,
    /// 1 = connecting to Tor, 2 = address spreading, 3 = online (test passed)
    stage: u8,
    reachable: bool,
    /// The open wallet runs on the built-in Arti.
    arti: bool,
    /// The bundled Tor files are not next to the app.
    files_missing: bool,
}

#[tauri::command]
fn tor_status(state: St<'_>) -> TorDto {
    let w = state.open.read().unwrap().clone();
    let arti = w.as_ref().is_some_and(|o| matches!(o.wallet.settings().tor, TorMode::Integrated));
    let st = w.and_then(|o| o.wallet.tor_status());
    let mut ready_at = state.tor_ready_at.lock().unwrap();
    let (s, pct, msg) = match st {
        None => ("off", 0, String::new()),
        Some(TorStatus::Starting(p)) => ("starting", p, String::new()),
        Some(TorStatus::Ready) => ("ready", 100, String::new()),
        Some(TorStatus::Failed(m)) => ("failed", 0, m),
    };
    if s == "ready" && ready_at.is_none() {
        *ready_at = Some(Instant::now());
    }
    if s != "ready" {
        *ready_at = None;
    }
    let reachable = s == "ready" && state.reachable.load(std::sync::atomic::Ordering::Relaxed);
    let elapsed = ready_at.map(|t| t.elapsed().as_secs()).unwrap_or(0);
    let (stage, overall) = match (s, reachable) {
        ("ready", true) => (3u8, 100u8),
        ("ready", false) => (2, (35 + (55 * elapsed.min(120) / 120)) as u8),
        ("starting", _) => (1, (pct as u32 * 35 / 100) as u8),
        _ => (1, 0),
    };
    let set = state.settings.lock().unwrap();
    TorDto {
        slatepack_only: set.tor_off,
        overall,
        stage,
        reachable,
        state: s.into(),
        percent: pct,
        message: msg,
        ready_for: ready_at.map(|t| t.elapsed().as_secs()).unwrap_or(0),
        engine: set.tor.clone(),
        bridges: set.bridges.clone(),
        arti,
        files_missing: set.tor != "arti" && !state.tor_bundle.present(),
    }
}

/// Connection diagnostics for the Repair tab. Returns plain facts and ids; the interface words them.
#[tauri::command]
async fn tor_diagnose(state: St<'_>) -> Result<serde_json::Value, String> {
    let tor = tor_status(state.clone());
    let log_path = state.root.join("orkowallet.log");
    let (net, skew, reach, hints) = blocking(move || {
        let net = orko_grin_core::diag::internet_ok();
        let skew = if net { orko_grin_core::diag::clock_skew_secs() } else { None };
        let reach = if net { orko_grin_core::diag::tor_direct_reach() } else { (0, 0) };
        let bytes = std::fs::read(&log_path).unwrap_or_default();
        let tail = &bytes[bytes.len().saturating_sub(400_000)..];
        let hints = orko_grin_core::diag::log_hints(&String::from_utf8_lossy(tail));
        Ok((net, skew, reach, hints))
    })
    .await?;
    let advice = if !net {
        "internet"
    } else if skew.is_some_and(|s| s.abs() > 300) {
        "clock"
    } else if tor.bridges == "none" && reach.0 == 0 {
        "bridge"
    } else if tor.state == "ready" && tor.reachable {
        "ok"
    } else if tor.state == "ready" && tor.ready_for < 300 {
        "wait"
    } else if tor.state == "starting" && !hints.contains(&"stuck") {
        "connecting"
    } else {
        "repair"
    };
    Ok(serde_json::json!({
        "internet": net,
        "skew": skew,
        "reach_ok": reach.0,
        "reach_total": reach.1,
        "tor_state": tor.state,
        "tor_percent": tor.percent,
        "tor_reachable": tor.reachable,
        "tor_ready_for": tor.ready_for,
        "tor_message": tor.message,
        "bridges": tor.bridges,
        "hints": hints,
        "advice": advice,
    }))
}

/// "Slatepack only" on or off. Saved for every wallet; applied at once to the open wallet when possible.
/// Returns false when the open wallet must be opened again for the change (integrated Arti engine).
#[tauri::command]
async fn tor_mode(state: St<'_>, off: bool) -> Result<bool, String> {
    state.settings.lock().unwrap().tor_off = off;
    state.save_settings()?;
    *state.tor_ready_at.lock().unwrap() = None;
    state.reachable.store(false, std::sync::atomic::Ordering::Relaxed);
    let Ok(w) = state.wallet() else { return Ok(true) };
    blocking(move || w.switch_tor(off)).await
}

/// Save bridge settings and apply them at once (restarts the bundled tor).
#[tauri::command]
async fn tor_apply(state: St<'_>, bridges: String, custom_bridges: String, engine: String) -> Result<bool, String> {
    let engine_changed;
    let lines = {
        let mut s = state.settings.lock().unwrap();
        if bridges == "custom" && custom_bridges.trim().is_empty() {
            return Err("En az bir köprü satırı yaz.".into());
        }
        s.bridges = bridges;
        s.custom_bridges = custom_bridges;
        engine_changed = s.tor != engine;
        s.tor = if engine == "arti" { "arti".into() } else { "bundled".into() };
        state.bridge_lines(&s)
    };
    state.save_settings()?;
    if engine_changed {
        return Ok(true); // needs reopen
    }
    if let Ok(w) = state.wallet() {
        if matches!(w.settings().tor, TorMode::Integrated) {
            return Ok(true); // Arti reads its settings when the wallet is opened
        }
        *state.tor_ready_at.lock().unwrap() = None;
        blocking(move || w.restart_tor(lines)).await?;
    }
    Ok(false)
}

/// While a wallet is open: once Tor is ready, keep testing that the wallet's own onion address
/// answers over Tor. Fast retries until it does, then a slow re-check to notice losing it.
fn reach_watcher(state: Arc<AppState>, ow: Arc<OpenWallet>) {
    use std::sync::atomic::Ordering::Relaxed;
    std::thread::spawn(move || {
        let mut fails = 0u32;
        // Tor is up but the onion address never answers: after a few minutes start tor again from a clean
        // state (new entry relays), once per session. The hint on the Tor card covers what is left.
        let mut stuck_since: Option<Instant> = None;
        // The clean restart may repeat, but not more often than every 15 minutes (a network that is down
        // for hours must not make tor restart in a loop).
        let mut last_heal: Option<Instant> = None;
        // tor.exe exited by itself: start it again, but not more often than every 30 seconds.
        let mut last_revive: Option<Instant> = None;
        // The loop sleeps at most about two minutes; a much longer gap on the wall clock means the computer
        // was asleep (or frozen), and tor's circuits and published address are dead after that.
        let mut last_tick = std::time::SystemTime::now();
        // How long the previous round slept; the sleep-detection below allows for it.
        let mut prev_pause = 0u64;
        loop {
            let open_still = state.open.read().unwrap().as_ref().map(|o| Arc::ptr_eq(&o.wallet, &ow.wallet)).unwrap_or(false);
            if !open_still {
                state.reachable.store(false, Relaxed);
                return;
            }
            let woke = std::time::SystemTime::now().duration_since(last_tick).map(|d| d > Duration::from_secs(prev_pause + 180)).unwrap_or(false);
            last_tick = std::time::SystemTime::now();
            if woke {
                orko_grin_core::tor::glog(log::Level::Info, "tor: the computer was asleep, starting tor again with fresh circuits");
                *state.tor_ready_at.lock().unwrap() = None;
                state.reachable.store(false, Relaxed);
                stuck_since = None;
                fails = 0;
                if let Err(e) = ow.wallet.restart_tor_same() {
                    orko_grin_core::tor::glog(log::Level::Warn, &format!("tor: restart after sleep failed: {e}"));
                }
                std::thread::sleep(Duration::from_secs(5));
                continue;
            }
            let pause = if matches!(ow.wallet.tor_status(), Some(TorStatus::Ready)) {
                if ow.wallet.self_check(25).is_ok() {
                    fails = 0;
                    stuck_since = None;
                    state.reachable.store(true, Relaxed);
                    // Healthy: look again only now and then. Every check builds a circuit to our own onion
                    // address, which costs battery and bandwidth, so a quiet wallet should not do it often.
                    if cfg!(target_os = "android") { 420 } else { 240 }
                } else {
                    fails += 1;
                    if fails >= 2 {
                        state.reachable.store(false, Relaxed);
                    }
                    let since = *stuck_since.get_or_insert_with(Instant::now);
                    if since.elapsed() > Duration::from_secs(240) && last_heal.map(|t| t.elapsed() > Duration::from_secs(900)).unwrap_or(true) {
                        last_heal = Some(Instant::now());
                        stuck_since = None;
                        orko_grin_core::tor::glog(log::Level::Warn, "tor: address unreachable for 4 min, restarting tor from a clean state");
                        *state.tor_ready_at.lock().unwrap() = None;
                        if let Err(e) = ow.wallet.reset_tor() {
                            orko_grin_core::tor::glog(log::Level::Warn, &format!("tor: clean restart failed: {e}"));
                        }
                    }
                    // Retry quickly at first, then back off so a network that is down does not keep Tor busy.
                    (8u64 << fails.saturating_sub(1).min(3)).min(60)
                }
            } else {
                // Tor (re)starting, e.g. after an account switch or a bridge change, or it has stopped.
                state.reachable.store(false, Relaxed);
                fails = 0;
                if matches!(ow.wallet.tor_status(), Some(TorStatus::Failed(_)))
                    && last_revive.map(|t| t.elapsed() > Duration::from_secs(30)).unwrap_or(true)
                {
                    last_revive = Some(Instant::now());
                    orko_grin_core::tor::glog(log::Level::Warn, "tor: tor stopped by itself, starting it again");
                    *state.tor_ready_at.lock().unwrap() = None;
                    if let Err(e) = ow.wallet.restart_tor_same() {
                        orko_grin_core::tor::glog(log::Level::Warn, &format!("tor: restart failed: {e}"));
                    }
                }
                2
            };
            prev_pause = pause;
            std::thread::sleep(Duration::from_secs(pause));
        }
    });
}

// ------------------------------------------------------------------ send / receive

#[tauri::command]
fn check_address(address: String) -> bool {
    orko_grin_core::is_valid_address(&address)
}

#[tauri::command]
async fn ping(state: St<'_>, address: String) -> Result<(), String> {
    let w = state.wallet()?;
    // A first contact with an onion usually takes 10-30 s; give up after 60 s (the UI shows progress).
    blocking(move || w.ping(&address, 60)).await
}

#[derive(Serialize)]
struct SendDto {
    /// "tor" = delivered and posted; "slatepack" = hand `message` to the receiver;
    /// "queued" = recipient offline, retried in the background.
    kind: String,
    slate_id: String,
    message: String,
    qr: String,
    tor_error: String,
    retry_minutes: u64,
}

#[tauri::command]
async fn max_sendable(state: St<'_>) -> Result<String, String> {
    let o = state.open()?;
    let min_conf = state.settings.lock().unwrap().send.min_confirmations.clamp(1, 10);
    blocking(move || {
        let (max, _, _) = o.wallet.max_sendable(min_conf, false)?;
        Ok(amount_to_hr_string(max, true))
    })
    .await
}

#[tauri::command]
async fn send(state: St<'_>, amount: String, address: String, password: Option<String>, method: String, send_max: Option<bool>) -> Result<SendDto, String> {
    let over_tor = method != "slatepack";
    if over_tor && address.trim().is_empty() {
        return Err("Tor ile göndermek için alıcının adresini yaz.".into());
    }
    let o = state.open()?;
    if over_tor && o.wallet.tor_is_off() {
        return Err("Tor kapalı (yalnızca Slatepack modu). Slatepack ile gönder ya da Tor'u aç.".into());
    }
    let cfg = state.settings.lock().unwrap().send.clone();
    if cfg.confirm_password {
        // Spending needs the password again (stops someone at an unlocked screen).
        state.throttle()?;
        let pw = password.unwrap_or_default();
        let w = o.wallet.clone();
        let r = blocking(move || w.recovery_phrase(&pw).map(|_| ())).await;
        state.attempt(r)?;
    }
    let opts = orko_grin_core::SendOptions {
        change_outputs: cfg.change_outputs,
        use_all: cfg.strategy == "all",
        ttl_blocks: (cfg.ttl_blocks > 0).then_some(cfg.ttl_blocks),
        fluff: cfg.fluff,
        tor: over_tor,
        amount_includes_fee: false,
    };
    let min_conf = cfg.min_confirmations.clamp(1, 10);
    let mut opts = opts;
    let amount = if send_max.unwrap_or(false) {
        // "Max": everything spendable goes out and the fee is taken from it.
        let w = o.wallet.clone();
        let (_, total, _) = blocking(move || w.max_sendable(min_conf, true)).await?;
        if total == 0 {
            return Err("Gönderilebilir bakiye yok.".into());
        }
        opts.amount_includes_fee = true;
        total
    } else {
        amount_from_hr_string(amount.trim().replace(',', ".").as_str()).map_err(|_| "Tutar geçersiz.".to_string())?
    };
    if amount == 0 {
        return Err("Tutar sıfırdan büyük olmalı.".into());
    }
    let dest = address.trim().to_string();
    if !dest.is_empty() && !orko_grin_core::is_valid_address(&dest) {
        return Err("Bu adres bu ağ için geçerli bir Grin adresi değil.".into());
    }
    let st = state.inner().clone();
    blocking(move || {
        let d = (!dest.is_empty()).then_some(dest.as_str());
        Ok(match o.wallet.send(amount, d, min_conf, &opts)? {
            SendOutcome::PostedOverTor { tx_slate_id } => SendDto {
                kind: "tor".into(),
                slate_id: tx_slate_id,
                message: String::new(),
                qr: String::new(),
                tor_error: String::new(),
                retry_minutes: 0,
            },
            SendOutcome::Slatepack { tx_slate_id, message, tor_error } => {
                save_slatepack(&st, &o.meta.id, &tx_slate_id, &message);
                SendDto {
                kind: "slatepack".into(),
                slate_id: tx_slate_id,
                qr: qr_svg(&message),
                message,
                tor_error: tor_error.unwrap_or_default(),
                retry_minutes: 0,
                }
            }
            SendOutcome::Unreached { tx_slate_id, error, pending } => {
                if cfg.retry {
                    spawn_send_job(st, o.clone(), tx_slate_id.clone(), pending, cfg.retry_minutes);
                    SendDto {
                        kind: "queued".into(),
                        slate_id: tx_slate_id,
                        message: String::new(),
                        qr: String::new(),
                        tor_error: error,
                        retry_minutes: cfg.retry_minutes,
                    }
                } else {
                    let _ = o.wallet.cancel(&tx_slate_id); // unlock the funds
                    anyhow::bail!("Alıcıya ulaşılamadı; işlem başarısız oldu, tutar serbest kaldı. Ayarlardan yeniden denemeyi açabilirsin.");
                }
            }
        })
    })
    .await
}

/// A payment waiting for an offline recipient.
#[derive(Clone, Serialize)]
struct JobView {
    slate_id: String,
    /// "retrying" | "done" | "failed" | "cancelled" | "paused"
    state: String,
    attempts: u32,
    max_attempts: u32,
    /// Seconds until the next attempt.
    next_in: u64,
    error: String,
}

struct ActiveGuard(Arc<AppState>);
impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.jobs_active.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

fn set_job(st: &AppState, id: &str, f: impl FnOnce(&mut JobView)) {
    if let Some(j) = st.jobs.lock().unwrap().get_mut(id) {
        f(j);
    }
}

/// Try the payment again every minute for `minutes` minutes, while this wallet stays open. When time
/// runs out the transaction is cancelled, which unlocks the funds. Nothing falls back to a Slatepack.
fn spawn_send_job(st: Arc<AppState>, ow: Arc<OpenWallet>, id: String, p: orko_grin_core::PendingSend, minutes: u64) {
    use std::sync::atomic::Ordering::SeqCst;
    let minutes = minutes.clamp(1, 240);
    st.jobs.lock().unwrap().insert(id.clone(), JobView { slate_id: id.clone(), state: "retrying".into(), attempts: 1, max_attempts: minutes as u32 + 1, next_in: 60, error: String::new() });
    st.jobs_active.fetch_add(1, SeqCst);
    std::thread::spawn(move || {
        let _g = ActiveGuard(st.clone());
        for n in 1..=minutes {
            for left in (0..60u64).rev() {
                std::thread::sleep(Duration::from_secs(1));
                let same = st.open.read().unwrap().as_ref().map(|o| Arc::ptr_eq(&o.wallet, &ow.wallet)).unwrap_or(false);
                let running = st.jobs.lock().unwrap().get(&id).map(|j| j.state == "retrying").unwrap_or(false);
                if st.jobs_stop.load(SeqCst) || !same || !running {
                    if running {
                        set_job(&st, &id, |j| j.state = "paused".into());
                    }
                    return;
                }
                set_job(&st, &id, |j| j.next_in = left);
            }
            set_job(&st, &id, |j| j.attempts = n as u32 + 1);
            match ow.wallet.retry_send(&p, 60) {
                Ok(()) => {
                    set_job(&st, &id, |j| j.state = "done".into());
                    return;
                }
                Err(e) => set_job(&st, &id, |j| j.error = e.to_string()),
            }
        }
        let _ = ow.wallet.cancel(&id);
        set_job(&st, &id, |j| j.state = "failed".into());
    });
}

#[tauri::command]
fn send_jobs(state: St<'_>) -> Vec<JobView> {
    state.jobs.lock().unwrap().values().cloned().collect()
}

#[derive(Serialize)]
struct ProcessDto {
    /// "returned" (signed, sent back over Tor) | "reply" (give `message` back) | "finalized"
    kind: String,
    message: String,
    qr: String,
    /// The reply is also being sent to the sender over Tor in the background.
    auto_return: bool,
}

/// A pasted Slatepack: an incoming payment is signed and the reply text comes back at once; if
/// the sender gave an address the reply is also pushed to them over Tor in the background.
#[tauri::command]
async fn process_slatepack(state: St<'_>, text: String) -> Result<ProcessDto, String> {
    let o = state.open()?;
    let w = o.wallet.clone();
    let wid = o.meta.id.clone();
    let st = state.inner().clone();
    blocking(move || {
        let sid = w.slatepack_id(&text).ok();
        let (outcome, pending) = w.process_slatepack(&text)?;
        // Slatepack only: the signed reply is handed back as text, never over Tor.
        let pending = if w.tor_is_off() { None } else { pending };
        let auto_return = pending.is_some();
        if let Some(p) = pending {
            let w2 = w.clone();
            std::thread::spawn(move || {
                if let Err(e) = w2.finish_return(p) {
                    orko_grin_core::tor::glog(log::Level::Warn, &format!("reply over Tor failed: {e}"));
                }
            });
        }
        let none = |kind: &str| ProcessDto { kind: kind.into(), message: String::new(), qr: String::new(), auto_return: false };
        Ok(match outcome {
            ProcessOutcome::Received(ReceiveOutcome::ReturnedOverTor) => none("returned"),
            ProcessOutcome::Received(ReceiveOutcome::Slatepack(m)) => {
                if let Some(id) = &sid {
                    save_slatepack(&st, &wid, id, &m);
                }
                ProcessDto { kind: "reply".into(), qr: qr_svg(&m), message: m, auto_return }
            }
            ProcessOutcome::Finalized { .. } => none("finalized"),
        })
    })
    .await
}

/// Chain scan progress (restore / repair): 0..100, or -1 when no scan is running.
#[tauri::command]
fn scan_progress() -> i32 {
    orko_grin_core::scan_progress()
}

#[tauri::command]
fn address_qr(text: String) -> String {
    qr_svg(&text)
}

// ------------------------------------------------------------------ node

#[derive(Serialize)]
struct NodeDto {
    /// "integrated" | "remote"
    mode: String,
    url: String,
    version: String,
    error: String,
    /// Seconds since the remote snapshot was taken.
    age: u64,
    view: Option<NodeView>,
    integrated_state: String,
    autostart: bool,
    /// Why the app stopped the built-in node itself (e.g. disk nearly full).
    note: String,
}

#[tauri::command]
fn node_view(state: St<'_>) -> NodeDto {
    let iv = state.node.view();
    let autostart = state.settings.lock().unwrap().node.autostart;
    if iv.state != "stopped" {
        return NodeDto {
            mode: "integrated".into(),
            url: state.node.settings.api_url(),
            version: format!("grin {}", grin_version()),
            error: iv.error.clone(),
            age: 0,
            integrated_state: iv.state.clone(),
            view: Some(iv),
            autostart,
            note: state.node.note(),
        };
    }
    let r = state.remote.lock().unwrap().clone();
    NodeDto {
        mode: "remote".into(),
        url: r.url,
        version: r.version,
        error: r.error,
        age: r.at.map(|t| t.elapsed().as_secs()).unwrap_or(0),
        view: r.view,
        integrated_state: iv.state,
        autostart,
        note: state.node.note(),
    }
}

fn grin_version() -> &'static str {
    "5.5.2"
}

#[tauri::command]
async fn node_start(state: St<'_>) -> Result<(), String> {
    if MOVE.lock().unwrap().active {
        return Err("Zincir verisi taşınıyor; bitince başlat.".into());
    }
    if let Some(gb) = free_gb_for(&state.node.dir()) {
        if gb < LOW_DISK_GB {
            return Err(format!("Diskte çok az yer kaldı ({gb:.1} GB). Yer aç ya da node için başka bir klasör seç."));
        }
    }
    let n = state.node.clone();
    blocking(move || n.start()).await
}

// ------------------------------------------------------------------ disk space guard

/// Below this the node is not started, and a running one is stopped cleanly.
const LOW_DISK_GB: f64 = 2.0;

fn free_gb_for(dir: &Path) -> Option<f64> {
    let mut probe = dir;
    while !probe.exists() {
        probe = probe.parent()?;
    }
    fs2::available_space(probe).ok().map(|b| b as f64 / 1e9)
}

// ------------------------------------------------------------------ send summary before sending

#[derive(Serialize)]
struct SendPreview {
    amount: String,
    fee: String,
    total: String,
}

/// What a payment would cost, for the confirmation step (nothing is locked).
#[tauri::command]
async fn send_preview(state: St<'_>, amount: String, send_max: Option<bool>) -> Result<SendPreview, String> {
    let o = state.open()?;
    let cfg = state.settings.lock().unwrap().send.clone();
    let min_conf = cfg.min_confirmations.clamp(1, 10);
    let w = o.wallet.clone();
    if send_max.unwrap_or(false) {
        let (amt, total, fee) = blocking(move || w.max_sendable(min_conf, false)).await?;
        return Ok(SendPreview { amount: amount_to_hr_string(amt, true), fee: amount_to_hr_string(fee, true), total: amount_to_hr_string(total, true) });
    }
    let a = amount_from_hr_string(amount.trim().replace(',', ".").as_str()).map_err(|_| "Tutar geçersiz.".to_string())?;
    if a == 0 {
        return Err("Tutar sıfırdan büyük olmalı.".into());
    }
    let opts = orko_grin_core::SendOptions {
        change_outputs: cfg.change_outputs,
        use_all: cfg.strategy == "all",
        ..Default::default()
    };
    let fee = blocking(move || w.estimate_fee(a, min_conf, &opts)).await?;
    Ok(SendPreview { amount: amount_to_hr_string(a, true), fee: amount_to_hr_string(fee, true), total: amount_to_hr_string(a + fee, true) })
}

// ------------------------------------------------------------------ payment proof check

#[derive(Serialize)]
struct ProofCheck {
    amount: String,
    sender: String,
    recipient: String,
    /// This wallet sent / received this payment.
    mine_sent: bool,
    mine_received: bool,
}

/// Check a payment proof: the kernel is on the chain and both signatures are valid (else an error).
#[tauri::command]
async fn verify_proof(state: St<'_>, proof: String) -> Result<ProofCheck, String> {
    let w = state.wallet()?;
    blocking(move || {
        let (a, s, r, sent, recv) = w.verify_proof(&proof)?;
        Ok(ProofCheck { amount: amount_to_hr_string(a, true), sender: s, recipient: r, mine_sent: sent, mine_received: recv })
    })
    .await
}

// ------------------------------------------------------------------ view key (watch-only)

/// The view key of the open wallet, after the password (it reveals every amount of this wallet).
#[tauri::command]
async fn view_key(state: St<'_>, password: String) -> Result<String, String> {
    state.throttle()?;
    let w = state.wallet()?;
    let w2 = w.clone();
    let r = blocking(move || w.recovery_phrase(&password).map(|_| ())).await;
    state.attempt(r)?;
    blocking(move || w2.view_key()).await
}

#[derive(Clone, Serialize, Deserialize, Default)]
struct ViewOutput {
    commit: String,
    value: String,
    height: u64,
    coinbase: bool,
}

#[derive(Serialize)]
struct ViewResult {
    total: String,
    outputs: Vec<ViewOutput>,
}

/// Watch another wallet with its view key: its unspent outputs and balance (read only, slow).
#[tauri::command]
async fn view_scan(state: St<'_>, key: String, since: String) -> Result<ViewResult, String> {
    let w = state.wallet()?;
    let start = scan_start(&state, &since);
    blocking(move || {
        let (total, outs) = w.view_scan(&key, start)?;
        Ok(ViewResult {
            total: amount_to_hr_string(total, true),
            outputs: outs.into_iter().map(|(c, v, h, cb)| ViewOutput { commit: c, value: amount_to_hr_string(v, true), height: h, coinbase: cb }).collect(),
        })
    })
    .await
}

fn is_view_key(k: &str) -> bool {
    k.len() == 64 && k.chars().all(|c| c.is_ascii_hexdigit())
}

/// Watch-only wallets of this network (read only: a view key, no seed).
#[tauri::command]
fn watches_list(state: St<'_>) -> Vec<Watch> {
    let s = state.settings.lock().unwrap();
    s.watches.get(&s.network).cloned().unwrap_or_default()
}

/// Add a watch-only wallet. `since` is a year, "all" or "" (whole chain).
#[tauri::command]
fn watch_add(state: St<'_>, name: String, key: String, since: String) -> Result<Watch, String> {
    let (name, key) = (name.trim().chars().take(40).collect::<String>(), key.trim().to_ascii_lowercase());
    if name.is_empty() {
        return Err("Cüzdana bir ad ver.".into());
    }
    if !is_view_key(&key) {
        return Err("Görüntüleme anahtarı 64 karakter (0-9, a-f) olmalı.".into());
    }
    let since = scan_start(&state, &since).unwrap_or(1);
    let w = {
        let mut s = state.settings.lock().unwrap();
        let net = s.network.clone();
        let l = s.watches.entry(net).or_default();
        if l.iter().any(|w| w.key == key) {
            return Err("Bu cüzdan zaten izleniyor.".into());
        }
        if l.len() >= 50 {
            return Err("En fazla 50 cüzdan izlenebilir.".into());
        }
        let w = Watch { id: format!("w{}{}", now_secs(), &key[..8]), name, key, since, ..Default::default() };
        l.push(w.clone());
        w
    };
    state.save_settings()?;
    Ok(w)
}

#[tauri::command]
fn watch_remove(state: St<'_>, id: String) -> Result<(), String> {
    {
        let mut s = state.settings.lock().unwrap();
        let net = s.network.clone();
        s.watches.entry(net).or_default().retain(|w| w.id != id);
    }
    state.save_settings()
}

#[tauri::command]
fn watch_rename(state: St<'_>, id: String, name: String) -> Result<(), String> {
    let name = name.trim().chars().take(40).collect::<String>();
    if name.is_empty() {
        return Err("Cüzdana bir ad ver.".into());
    }
    {
        let mut s = state.settings.lock().unwrap();
        let net = s.network.clone();
        if let Some(w) = s.watches.entry(net).or_default().iter_mut().find(|w| w.id == id) {
            w.name = name;
        }
    }
    state.save_settings()
}

/// Read a watch-only wallet's balance from the chain (no wallet needs to be open). Slow.
#[tauri::command]
async fn watch_scan(state: St<'_>, id: String) -> Result<Watch, String> {
    let (w, nodes, net) = {
        let s = state.settings.lock().unwrap();
        let w = s.watches.get(&s.network).and_then(|l| l.iter().find(|w| w.id == id)).cloned().ok_or("Bu izleme cüzdanı bulunamadı.")?;
        (w, s.pool_nodes(), s.network())
    };
    if orko_grin_core::watch_progress() >= 0 {
        return Err("Başka bir tarama sürüyor; bitince tekrar dene.".into());
    }
    let (key, since) = (w.key.clone(), w.since);
    let (total, tip, outs) = blocking(move || orko_grin_core::watch_scan(net, &nodes, &key, since)).await?;
    let out = {
        let mut s = state.settings.lock().unwrap();
        let net = s.network.clone();
        let w = s.watches.entry(net).or_default().iter_mut().find(|x| x.id == id).ok_or("Bu izleme cüzdanı bulunamadı.")?;
        w.total = amount_to_hr_string(total, true);
        w.at = now_secs();
        w.tip = tip;
        w.outputs = outs.into_iter().map(|o| ViewOutput { commit: o.commit, value: amount_to_hr_string(o.value, true), height: o.height, coinbase: o.coinbase }).collect();
        w.outputs.sort_by(|a, b| b.height.cmp(&a.height));
        w.clone()
    };
    state.save_settings()?;
    Ok(out)
}

/// Percent of the running watch-only scan, -1 when none runs.
#[tauri::command]
fn watch_progress() -> i32 {
    orko_grin_core::watch_progress()
}

// ------------------------------------------------------------------ outputs (coins) of the open wallet

#[derive(Serialize)]
struct OutputDto {
    commit: String,
    value: String,
    height: u64,
    status: String,
    coinbase: bool,
    lock_height: u64,
    tx_id: Option<u32>,
}

#[tauri::command]
async fn outputs_list(state: St<'_>, include_spent: bool) -> Result<Vec<OutputDto>, String> {
    let w = state.wallet()?;
    blocking(move || {
        Ok(w.outputs(include_spent)?
            .into_iter()
            .map(|(commit, v, height, status, coinbase, lock_height, tx_id)| OutputDto { commit, value: amount_to_hr_string(v, true), height, status, coinbase, lock_height, tx_id })
            .collect())
    })
    .await
}

// ------------------------------------------------------------------ Slatepack as a file

/// Save a Slatepack text as a `.slatepack` file in Downloads (grin-wallet and Grim read these).
#[tauri::command]
fn slatepack_save(app: tauri::AppHandle, text: String, name: Option<String>) -> Result<String, String> {
    let t = text.trim();
    if !t.starts_with("BEGINSLATEPACK") || t.len() > 2_000_000 {
        return Err("Bu bir Slatepack metni değil.".into());
    }
    let dir = app.path().download_dir().map_err(|e| e.to_string())?;
    let base = safe_name(name.as_deref().unwrap_or("slatepack"));
    let path = dir.join(format!("{}-{}.slatepack", if base.is_empty() { "slatepack".into() } else { base }, stamp()));
    std::fs::write(&path, format!("{t}\n")).map_err(|e| e.to_string())?;
    Ok(path.to_string_lossy().into_owned())
}

// ------------------------------------------------------------------ QR from a picture (camera photo or screenshot)

/// Read a QR code from a greyscale picture the page prepared (width x height bytes, base64).
#[tauri::command]
fn qr_decode(width: usize, height: usize, gray: String) -> Result<String, String> {
    use base64::Engine;
    let px = base64::engine::general_purpose::STANDARD.decode(gray.as_bytes()).map_err(|_| "Resim okunamadı.".to_string())?;
    if width == 0 || height == 0 || width > 4000 || height > 4000 || px.len() != width * height {
        return Err("Resim okunamadı.".into());
    }
    let mut img = rqrr::PreparedImage::prepare_from_greyscale(width, height, |x, y| px[y * width + x]);
    for g in img.detect_grids() {
        if let Ok((_, content)) = g.decode() {
            return Ok(content);
        }
    }
    Err("Resimde QR kod bulunamadı.".into())
}

// ------------------------------------------------------------------ grin: links

/// "grin:grin1...?amount=5" / "grin://grin1..." / a bare address: (address, amount).
fn parse_grin_link(s: &str) -> Option<(String, String)> {
    let s = s.trim();
    let rest = s.strip_prefix("grin://").or_else(|| s.strip_prefix("grin:")).unwrap_or(s);
    let (addr, query) = rest.split_once('?').unwrap_or((rest, ""));
    let addr = addr.trim_end_matches('/').to_string();
    if !(addr.starts_with("grin1") || addr.starts_with("tgrin1")) || addr.len() > 120 || !addr.chars().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    let amount = query
        .split('&')
        .find_map(|kv| kv.strip_prefix("amount="))
        .filter(|a| a.len() <= 20 && a.chars().all(|c| c.is_ascii_digit() || c == '.'))
        .unwrap_or("")
        .to_string();
    Some((addr, amount))
}

static PENDING_LINK: Mutex<Option<(String, String)>> = Mutex::new(None);

/// A `grin:` link the app was opened with (or got from a second launch), once.
#[tauri::command]
fn take_link() -> Option<(String, String)> {
    PENDING_LINK.lock().unwrap().take()
}

fn accept_link_args(app: &tauri::AppHandle, args: &[String]) {
    use tauri::Emitter;
    if let Some(l) = args.iter().skip(1).find_map(|a| a.starts_with("grin:").then(|| parse_grin_link(a)).flatten()) {
        *PENDING_LINK.lock().unwrap() = Some(l);
        let _ = app.emit("grin-link", ());
    }
}

/// Make `grin:` links open this app (Windows: for the current user only, no admin rights) or undo it.
#[tauri::command]
fn grin_links(state: St<'_>, on: bool) -> Result<(), String> {
    #[cfg(windows)]
    {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let key = r"HKCU\Software\Classes\grin";
        let run = |args: &[&str]| -> Result<(), String> {
            let ok = std::process::Command::new("reg").args(args).status().map_err(|e| e.to_string())?.success();
            if ok { Ok(()) } else { Err("Windows kaydı değiştirilemedi.".into()) }
        };
        if on {
            run(&["add", key, "/ve", "/d", "URL:Grin payment", "/f"])?;
            run(&["add", key, "/v", "URL Protocol", "/d", "", "/f"])?;
            let cmd = format!("\"{}\" \"%1\"", exe.display());
            run(&["add", &format!(r"{key}\shell\open\command"), "/ve", "/d", &cmd, "/f"])?;
        } else {
            let _ = std::process::Command::new("reg").args(["delete", key, "/f"]).status();
        }
    }
    #[cfg(not(windows))]
    if on {
        return Err("grin: bağlantıları şimdilik yalnızca Windows'ta kaydedilebiliyor.".into());
    }
    state.settings.lock().unwrap().grin_links = on;
    state.save_settings()
}

// ------------------------------------------------------------------ settings backup

/// Address book, notes, node lists and preferences in one file in Downloads (no keys, no passwords).
#[tauri::command]
fn settings_export(app: tauri::AppHandle, state: St<'_>) -> Result<String, String> {
    let s = state.settings.lock().unwrap().clone();
    let mut notes = serde_json::Map::new();
    if let Ok(rd) = std::fs::read_dir(state.wallets_dir()) {
        for e in rd.flatten() {
            let id = e.file_name().to_string_lossy().into_owned();
            let n = read_notes(&state, &id);
            if !n.is_empty() {
                notes.insert(id, serde_json::to_value(n).unwrap_or_default());
            }
        }
    }
    let mut node = s.node.clone();
    node.dir = String::new(); // a folder of this computer
    let out = serde_json::json!({
        "orkowallet_settings": 1,
        "theme": s.theme, "palette": s.palette, "language": s.language, "price": s.price,
        "notify_payments": s.notify_payments, "notify_tor": s.notify_tor, "auto_lock_minutes": s.auto_lock_minutes,
        "custom_nodes": s.custom_nodes, "preferred_node": s.preferred_node,
        "node": node, "send": s.send, "contacts": s.contacts,
        "notes": { s.network.clone(): notes },
    });
    let dir = app.path().download_dir().map_err(|e| e.to_string())?;
    let path = dir.join(format!("OrkoWallet-settings-{}.json", stamp()));
    std::fs::write(&path, serde_json::to_string_pretty(&out).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    Ok(path.to_string_lossy().into_owned())
}

/// Take settings from such a file: contacts and nodes are added to the ones here, notes go to wallets
/// with the same id, preferences replace the current ones.
#[tauri::command]
fn settings_import(state: St<'_>, json: String) -> Result<(), String> {
    if json.len() > 5_000_000 {
        return Err("Dosya çok büyük.".into());
    }
    let v: serde_json::Value = serde_json::from_str(&json).map_err(|_| "Bu bir OrkoWallet ayar dosyası değil.".to_string())?;
    if v.get("orkowallet_settings").is_none() {
        return Err("Bu bir OrkoWallet ayar dosyası değil.".into());
    }
    let net = {
        let mut s = state.settings.lock().unwrap();
        let str_of = |k: &str| v.get(k).and_then(|x| x.as_str()).map(String::from);
        if let Some(t) = str_of("theme") { s.theme = t; }
        if let Some(t) = str_of("palette") { s.palette = t; }
        if let Some(t) = str_of("language") { s.language = t; }
        if let Some(t) = str_of("price") { s.price = t; }
        if let Some(b) = v.get("notify_payments").and_then(|x| x.as_bool()) { s.notify_payments = b; }
        if let Some(b) = v.get("notify_tor").and_then(|x| x.as_bool()) { s.notify_tor = b; }
        if let Some(n) = v.get("auto_lock_minutes").and_then(|x| x.as_u64()) { s.auto_lock_minutes = (n as u32).min(24 * 60); }
        if let Ok(mut n) = serde_json::from_value::<NodeCfg>(v.get("node").cloned().unwrap_or_default()) {
            n.dir = std::mem::take(&mut s.node.dir);
            s.node = n;
        }
        if let Ok(send) = serde_json::from_value::<SendCfg>(v.get("send").cloned().unwrap_or_default()) { s.send = send; }
        if let Ok(m) = serde_json::from_value::<BTreeMap<String, Vec<String>>>(v.get("custom_nodes").cloned().unwrap_or_default()) {
            for (net, list) in m {
                let e = s.custom_nodes.entry(net).or_default();
                for u in list {
                    if is_http_url(&u) && !e.contains(&u) { e.push(u); }
                }
            }
        }
        if let Ok(m) = serde_json::from_value::<BTreeMap<String, Vec<Contact>>>(v.get("contacts").cloned().unwrap_or_default()) {
            for (net, list) in m {
                let e = s.contacts.entry(net).or_default();
                for c in list {
                    if !e.iter().any(|x| x.address == c.address) && e.len() < 500 { e.push(c); }
                }
                e.sort_by_key(|c| c.name.to_lowercase());
            }
        }
        s.network.clone()
    };
    if let Some(m) = v.get("notes").and_then(|n| n.get(&net)).and_then(|n| n.as_object()) {
        for (id, n) in m {
            let (Ok(_), Ok(add)) = (state.wallet_dir(id), serde_json::from_value::<BTreeMap<String, String>>(n.clone())) else { continue };
            if !state.wallet_dir(id).map(|d| d.exists()).unwrap_or(false) { continue; }
            let mut cur = read_notes(&state, id);
            for (k, t) in add { cur.entry(k).or_insert(t); }
            if let Some(p) = notes_file(&state, id) {
                let _ = std::fs::write(p, serde_json::to_string_pretty(&cur).unwrap_or_default());
            }
        }
    }
    state.save_settings()
}

// ------------------------------------------------------------------ address book

#[tauri::command]
fn contacts_list(state: St<'_>) -> Vec<Contact> {
    let s = state.settings.lock().unwrap();
    s.contacts.get(&s.network).cloned().unwrap_or_default()
}

/// Add or rename a contact (one name per address) of the current network.
#[tauri::command]
fn contact_save(state: St<'_>, name: String, address: String) -> Result<Vec<Contact>, String> {
    let name: String = name.trim().chars().filter(|c| !c.is_control()).take(40).collect();
    let address = address.trim().to_string();
    if name.is_empty() {
        return Err("Kişiye bir ad ver.".into());
    }
    if !orko_grin_core::is_valid_address(&address) {
        return Err("Bu adres bu ağ için geçerli bir Grin adresi değil.".into());
    }
    let list = {
        let mut s = state.settings.lock().unwrap();
        let net = s.network.clone();
        let list = s.contacts.entry(net).or_default();
        list.retain(|c| c.address != address);
        if list.len() >= 500 {
            return Err("Adres defteri dolu (500 kişi).".into());
        }
        list.push(Contact { name, address });
        list.sort_by_key(|c| c.name.to_lowercase());
        list.clone()
    };
    state.save_settings()?;
    Ok(list)
}

#[tauri::command]
fn contact_remove(state: St<'_>, address: String) -> Result<Vec<Contact>, String> {
    let list = {
        let mut s = state.settings.lock().unwrap();
        let net = s.network.clone();
        let list = s.contacts.entry(net).or_default();
        list.retain(|c| c.address != address.trim());
        list.clone()
    };
    state.save_settings()?;
    Ok(list)
}

// ------------------------------------------------------------------ transaction notes (this device only)

fn notes_file(state: &AppState, wallet_id: &str) -> Option<PathBuf> {
    state.wallet_dir(wallet_id).ok().map(|d| d.join("orko-notes.json"))
}

fn read_notes(state: &AppState, wallet_id: &str) -> BTreeMap<String, String> {
    notes_file(state, wallet_id)
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

/// Notes of the open wallet: transaction id -> text.
#[tauri::command]
fn tx_notes(state: St<'_>) -> Result<BTreeMap<String, String>, String> {
    let o = state.open()?;
    Ok(read_notes(&state, &o.meta.id))
}

#[tauri::command]
fn tx_note_set(state: St<'_>, slate_id: String, note: String) -> Result<(), String> {
    let o = state.open()?;
    let id = slate_id.trim().to_string();
    if id.is_empty() || id.len() > 64 {
        return Err("geçersiz işlem".into());
    }
    let note: String = note.trim().chars().filter(|c| *c == '\n' || !c.is_control()).take(300).collect();
    let mut m = read_notes(&state, &o.meta.id);
    if note.is_empty() {
        m.remove(&id);
    } else {
        m.insert(id, note);
    }
    let p = notes_file(&state, &o.meta.id).ok_or("geçersiz cüzdan")?;
    std::fs::write(p, serde_json::to_string_pretty(&m).map_err(|e| e.to_string())?).map_err(|e| e.to_string())
}

// ------------------------------------------------------------------ backup reminder

/// The recovery phrase of the open wallet is backed up (checked at creation, typed at restore, or the
/// user said so): the reminder does not come back.
#[tauri::command]
fn backup_ack(state: St<'_>) -> Result<(), String> {
    let o = state.open()?;
    {
        let mut s = state.settings.lock().unwrap();
        if !s.backup_ok.contains(&o.meta.id) {
            s.backup_ok.push(o.meta.id.clone());
        }
    }
    state.save_settings()
}

// ------------------------------------------------------------------ update notice (opt-in)

const RELEASES_API: &str = "https://api.github.com/repos/orkorepo/orkowallet-grin/releases/latest";
const RELEASES_PAGE: &str = "https://github.com/orkorepo/orkowallet-grin/releases";

#[derive(Serialize)]
struct UpdateDto {
    version: String,
    url: String,
}

fn version_tuple(v: &str) -> Vec<u64> {
    v.trim().trim_start_matches(['v', 'V']).split(['.', '-']).take(3).map(|p| p.parse().unwrap_or(0)).collect()
}

/// A newer release on GitHub, when the user turned the check on. Only tells; nothing is downloaded.
#[tauri::command]
async fn update_check(state: St<'_>) -> Result<Option<UpdateDto>, String> {
    if !state.settings.lock().unwrap().update_check {
        return Ok(None);
    }
    let v: serde_json::Value = blocking(|| {
        Ok(ureq::get(RELEASES_API)
            .set("User-Agent", "OrkoWallet")
            .set("Accept", "application/vnd.github+json")
            .timeout(Duration::from_secs(15))
            .call()?
            .into_json()?)
    })
    .await?;
    let tag = v.get("tag_name").and_then(|x| x.as_str()).unwrap_or_default().to_string();
    if tag.is_empty() || version_tuple(&tag) <= version_tuple(env!("CARGO_PKG_VERSION")) {
        return Ok(None);
    }
    let url = v
        .get("html_url")
        .and_then(|x| x.as_str())
        .filter(|u| u.starts_with(RELEASES_PAGE))
        .unwrap_or(RELEASES_PAGE)
        .to_string();
    Ok(Some(UpdateDto { version: tag.trim_start_matches(['v', 'V']).to_string(), url }))
}

/// Open the release page in the browser (only this repository's releases).
#[tauri::command]
fn open_release(url: String) -> Result<(), String> {
    if !url.starts_with(RELEASES_PAGE) || url.contains(char::is_whitespace) {
        return Err("geçersiz adres".into());
    }
    open_with_system(&url)
}

// ------------------------------------------------------------------ payment requests (Grin invoices)

#[derive(Serialize)]
struct InvoiceDto {
    slate_id: String,
    message: String,
    qr: String,
}

/// Ask for an amount: the request goes to the payer as a Slatepack text; their reply is pasted back in
/// the Slatepack window, which finishes and posts the payment.
#[tauri::command]
async fn invoice_create(state: St<'_>, amount: String) -> Result<InvoiceDto, String> {
    let o = state.open()?;
    let amount = amount_from_hr_string(amount.trim().replace(',', ".").as_str()).map_err(|_| "Tutar geçersiz.".to_string())?;
    if amount == 0 {
        return Err("Tutar sıfırdan büyük olmalı.".into());
    }
    let st = state.inner().clone();
    let w = o.wallet.clone();
    let wid = o.meta.id.clone();
    blocking(move || {
        let (id, m) = w.issue_invoice(amount)?;
        save_slatepack(&st, &wid, &id, &m);
        Ok(InvoiceDto { slate_id: id, qr: qr_svg(&m), message: m })
    })
    .await
}

#[derive(Serialize)]
struct InvoiceInfo {
    amount: String,
    from: String,
}

/// A pasted payment request: its amount and who asks, before anything is paid.
#[tauri::command]
async fn invoice_read(state: St<'_>, text: String) -> Result<Option<InvoiceInfo>, String> {
    let w = state.wallet()?;
    blocking(move || {
        Ok(w.read_invoice(&text)?.map(|(a, from)| InvoiceInfo {
            amount: amount_to_hr_string(a, true),
            from: from.unwrap_or_default(),
        }))
    })
    .await
}

/// Pay a payment request; returns the reply Slatepack for the requester.
#[tauri::command]
async fn invoice_pay(state: St<'_>, text: String, password: Option<String>) -> Result<InvoiceDto, String> {
    let o = state.open()?;
    let cfg = state.settings.lock().unwrap().send.clone();
    if cfg.confirm_password {
        state.throttle()?;
        let pw = password.unwrap_or_default();
        let w = o.wallet.clone();
        let r = blocking(move || w.recovery_phrase(&pw).map(|_| ())).await;
        state.attempt(r)?;
    }
    let opts = orko_grin_core::SendOptions {
        change_outputs: cfg.change_outputs,
        use_all: cfg.strategy == "all",
        ttl_blocks: (cfg.ttl_blocks > 0).then_some(cfg.ttl_blocks),
        fluff: cfg.fluff,
        tor: false,
        amount_includes_fee: false,
    };
    let min_conf = cfg.min_confirmations.clamp(1, 10);
    let st = state.inner().clone();
    let w = o.wallet.clone();
    let wid = o.meta.id.clone();
    blocking(move || {
        let (id, m) = w.pay_invoice(&text, min_conf, &opts)?;
        save_slatepack(&st, &wid, &id, &m);
        Ok(InvoiceDto { slate_id: id, qr: qr_svg(&m), message: m })
    })
    .await
}

/// GRIN price in BTC or USDT for the "≈" line under the balance: the last trade on Orkoswap
/// (public ticker, the same one aggregators read). Asked at most every 5 minutes; mainnet only and only
/// when the user turned it on.
#[derive(Clone, Serialize)]
struct PriceDto {
    currency: String,
    /// Where this price came from: "orkoswap", "coingecko" or "cmc".
    source: String,
    /// The source chosen in Settings could not be reached, so `source` is Orkoswap instead.
    fallback: bool,
    price: f64,
    /// Unix seconds of the reading.
    at: i64,
    /// No trade on that pair in the last 24 hours: the price may be old.
    stale: bool,
}

type Prices = HashMap<String, (f64, bool)>;

/// The last good reading of every source. The public price services allow only a few requests a minute, so:
/// one request at a time (the lock is held while asking), a reading is used for five minutes, a refused
/// source is asked again after a minute, and its last reading stays in use for up to an hour meanwhile.
#[derive(Default)]
struct PriceBook {
    good: HashMap<&'static str, (Instant, i64, Prices)>,
    failed: HashMap<&'static str, Instant>,
}

static PRICE_BOOK: std::sync::LazyLock<Mutex<PriceBook>> = std::sync::LazyLock::new(Default::default);

impl PriceBook {
    fn reading(&mut self, src: &'static str, fetch: &dyn Fn(&str) -> anyhow::Result<Prices>) -> Option<(i64, Prices)> {
        let within = |t: &Instant, secs: u64| t.elapsed() < Duration::from_secs(secs);
        let fresh = self.good.get(src).is_some_and(|g| within(&g.0, 300));
        if !fresh && !self.failed.get(src).is_some_and(|t| within(t, 60)) {
            match fetch(src) {
                Ok(m) if !m.is_empty() => {
                    self.failed.remove(src);
                    self.good.insert(src, (Instant::now(), now_secs() as i64, m));
                }
                r => {
                    let why = r.err().map(|e| e.to_string()).unwrap_or_else(|| "no price in the answer".into());
                    orko_grin_core::tor::glog(log::Level::Warn, &format!("price: {src}: {why}"));
                    self.failed.insert(src, Instant::now());
                }
            }
        }
        self.good.get(src).filter(|g| within(&g.0, 3600)).map(|g| (g.1, g.2.clone()))
    }

    /// The chosen source, or Orkoswap when it has nothing to show: (source used, time, prices).
    fn price(&mut self, src: &'static str, fetch: &dyn Fn(&str) -> anyhow::Result<Prices>) -> Option<(&'static str, i64, Prices)> {
        [src, "orkoswap"].into_iter().find_map(|s| self.reading(s, fetch).map(|(at, m)| (s, at, m)))
    }
}

fn fetch_prices(src: &str) -> anyhow::Result<Prices> {
    match src {
        "coingecko" => fetch_coingecko(),
        "cmc" => fetch_cmc(),
        _ => fetch_ticker(),
    }
}

/// CoinGecko's market price of grin in BTC and USD (USD stands in for USDT).
fn fetch_coingecko() -> anyhow::Result<Prices> {
    let v: serde_json::Value = ureq::get("https://api.coingecko.com/api/v3/simple/price?ids=grin&vs_currencies=btc,usd")
        .set("User-Agent", "OrkoWallet")
        .timeout(Duration::from_secs(15))
        .call()?
        .into_json()?;
    let g = v.get("grin").ok_or_else(|| anyhow::anyhow!("no grin price"))?;
    let mut out = HashMap::new();
    for (k, cur) in [("btc", "btc"), ("usd", "usdt")] {
        if let Some(p) = g.get(k).and_then(|x| x.as_f64()).filter(|p| p.is_finite() && *p > 0.0) {
            out.insert(cur.to_string(), (p, false));
        }
    }
    Ok(out)
}

/// CoinMarketCap's public quote of grin (CMC id 3709) in BTC (id 1) and USD (id 2781). The page API
/// has no fixed contract, so the reader looks for the price under the names it has used.
fn fetch_cmc() -> anyhow::Result<Prices> {
    let v: serde_json::Value = ureq::get("https://api.coinmarketcap.com/data-api/v3/cryptocurrency/quote/latest?id=3709&convertId=1,2781")
        .set("User-Agent", "OrkoWallet")
        .timeout(Duration::from_secs(15))
        .call()?
        .into_json()?;
    Ok(cmc_prices(&v))
}

fn cmc_prices(v: &serde_json::Value) -> Prices {
    let coin = v.pointer("/data/0").or_else(|| v.get("data")).unwrap_or(v);
    let quotes = coin.get("quotes").or_else(|| coin.get("quote")).cloned().unwrap_or_default();
    let list: Vec<(String, serde_json::Value)> = match quotes {
        serde_json::Value::Array(a) => a.into_iter().map(|q| {
            let n = q.get("name").or_else(|| q.get("convertId")).or_else(|| q.get("symbol")).map(|x| x.to_string().trim_matches('"').to_string()).unwrap_or_default();
            (n, q)
        }).collect(),
        serde_json::Value::Object(m) => m.into_iter().collect(),
        _ => vec![],
    };
    let mut out = HashMap::new();
    for (name, q) in list {
        let cur = match name.to_ascii_uppercase().as_str() {
            "1" | "BTC" => "btc",
            "2781" | "USD" | "825" | "USDT" => "usdt",
            _ => continue,
        };
        if let Some(p) = q.get("price").and_then(|x| x.as_f64()).filter(|p| p.is_finite() && *p > 0.0) {
            out.entry(cur.to_string()).or_insert((p, false));
        }
    }
    out
}

fn fetch_ticker() -> anyhow::Result<Prices> {
    let v: serde_json::Value = ureq::get("https://orkoswap.io/api/v1/ticker")
        .set("User-Agent", "OrkoWallet")
        .timeout(Duration::from_secs(15))
        .call()?
        .into_json()?;
    let mut out = HashMap::new();
    for (pair, cur) in [("GRIN_BTC", "btc"), ("GRIN_USDT", "usdt")] {
        let Some(t) = v.get(pair) else { continue };
        if let Some(p) = t.get("last_price").and_then(|x| x.as_f64()) {
            if p.is_finite() && p > 0.0 {
                let vol = t.get("base_volume").and_then(|x| x.as_f64()).unwrap_or(0.0);
                out.insert(cur.to_string(), (p, !(vol > 0.0)));
            }
        }
    }
    Ok(out)
}

#[tauri::command]
async fn grin_price(state: St<'_>) -> Result<Option<PriceDto>, String> {
    let (cur, net, src) = {
        let s = state.settings.lock().unwrap();
        (s.price.clone(), s.network(), match s.price_source.as_str() { "coingecko" => "coingecko", "cmc" => "cmc", _ => "orkoswap" })
    };
    if !["btc", "usdt"].contains(&cur.as_str()) || net != Network::Mainnet {
        return Ok(None);
    }
    let (used, at, map) = blocking(move || {
        let mut book = PRICE_BOOK.lock().unwrap_or_else(|e| e.into_inner());
        book.price(src, &fetch_prices).ok_or_else(|| anyhow::anyhow!("no price source answered"))
    })
    .await?;
    Ok(map.get(&cur).map(|&(price, stale)| PriceDto { currency: cur, source: used.to_string(), fallback: used != src, price, at, stale }))
}

/// What the "run your own node" dialog shows before the first start.
#[derive(Serialize)]
struct NodePrepare {
    /// Folder the chain data goes to (network folder included).
    dir: String,
    /// The folder the user chose (empty = default), as typed.
    custom: String,
    default_dir: String,
    has_data: bool,
    /// Free space where the chain data goes, in GB (None when unknown).
    free_gb: Option<f64>,
    /// Snapshots exist for mainnet and testnet only.
    fast_ok: bool,
    /// The folder can be changed on desktop; Android keeps the app folder.
    dir_ok: bool,
}

fn node_prepare_of(state: &AppState) -> NodePrepare {
    let n = &state.node;
    let dir = n.dir();
    // free space of the nearest folder that exists
    let mut probe = dir.as_path();
    while !probe.exists() {
        match probe.parent() {
            Some(p) => probe = p,
            None => break,
        }
    }
    NodePrepare {
        dir: dir.to_string_lossy().into_owned(),
        custom: state.settings.lock().unwrap().node.dir.clone(),
        default_dir: n.settings.dir.to_string_lossy().into_owned(),
        has_data: n.has_chain_data(),
        free_gb: fs2::available_space(probe).ok().map(|b| b as f64 / 1e9),
        fast_ok: matches!(n.settings.network, Network::Mainnet | Network::Testnet),
        dir_ok: !cfg!(target_os = "android"),
    }
}

#[tauri::command]
fn node_prepare(state: St<'_>) -> NodePrepare {
    node_prepare_of(&state)
}

/// Check a folder typed for the chain data: (typed text, full folder with the network name, or None =
/// the default folder). The folder is created and must be writable.
fn node_target(state: &AppState, dir: &str) -> Result<(String, Option<PathBuf>), String> {
    if cfg!(target_os = "android") {
        return Err("Bu cihazda node klasörü değiştirilemez.".into());
    }
    if state.node.is_running() || orko_grin_core::fastsync::view().active || MOVE.lock().unwrap().active {
        return Err("Önce gömülü node'u durdur.".into());
    }
    let dir = dir.trim().trim_matches('"').to_string();
    if dir.is_empty() {
        return Ok((dir, None));
    }
    let p = PathBuf::from(&dir);
    if !p.is_absolute() {
        return Err("Tam bir klasör yolu yaz (ör. D:\\GrinNode).".into());
    }
    let full = p.join(net_name(state.node.settings.network));
    std::fs::create_dir_all(&full).map_err(|e| format!("Klasör oluşturulamadı: {e}"))?;
    let test = full.join(".orko-write-test");
    std::fs::write(&test, b"ok").map_err(|e| format!("Bu klasöre yazılamıyor: {e}"))?;
    let _ = std::fs::remove_file(&test);
    Ok((dir, Some(full)))
}

/// Keep the chain data in another folder (empty = back to the default). Only while the node is stopped.
/// Chain data already in the old folder stays there (see `node_move_dir` to take it along).
#[tauri::command]
fn node_set_dir(state: St<'_>, dir: String) -> Result<NodePrepare, String> {
    let (dir, target) = node_target(&state, &dir)?;
    state.node.set_dir(target).map_err(|e| e.to_string())?;
    state.settings.lock().unwrap().node.dir = dir;
    state.save_settings()?;
    Ok(node_prepare_of(&state))
}

#[derive(Clone, Serialize, Default)]
struct MoveView {
    active: bool,
    done: u64,
    total: u64,
    error: String,
    finished: bool,
}

static MOVE: Mutex<MoveView> = Mutex::new(MoveView { active: false, done: 0, total: 0, error: String::new(), finished: false });

fn dir_size(p: &Path) -> u64 {
    std::fs::read_dir(p)
        .map(|rd| {
            rd.flatten()
                .map(|e| match e.file_type() {
                    Ok(t) if t.is_dir() => dir_size(&e.path()),
                    _ => e.metadata().map(|m| m.len()).unwrap_or(0),
                })
                .sum()
        })
        .unwrap_or(0)
}

fn copy_counted(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let target = to.join(e.file_name());
        if e.file_type()?.is_dir() {
            copy_counted(&e.path(), &target)?;
        } else {
            let n = std::fs::copy(e.path(), &target)?;
            MOVE.lock().unwrap().done += n;
        }
    }
    Ok(())
}

/// Move the existing chain data to another folder and keep it there from now on. A rename when both are
/// on the same drive, otherwise a copy (shown with progress) and then the old copy is removed. On any
/// error the old folder stays in use and untouched.
#[tauri::command]
fn node_move_dir(state: St<'_>, dir: String) -> Result<(), String> {
    let (typed, target) = node_target(&state, &dir)?;
    let from = state.node.dir().join("chain_data");
    let new_dir = target.clone().unwrap_or_else(|| state.node.settings.dir.clone());
    let to = new_dir.join("chain_data");
    if from == to {
        return Err("Zincir verisi zaten bu klasörde.".into());
    }
    if std::fs::read_dir(&to).map(|mut d| d.next().is_some()).unwrap_or(false) {
        return Err("Hedef klasörde zaten zincir verisi var.".into());
    }
    let total = dir_size(&from);
    if let Ok(free) = fs2::available_space(&new_dir) {
        if free < total + 512 * 1024 * 1024 {
            return Err(format!("Hedefte yeterli yer yok: {:.1} GB gerekli, {:.1} GB boş.", total as f64 / 1e9, free as f64 / 1e9));
        }
    }
    *MOVE.lock().unwrap() = MoveView { active: true, total, ..Default::default() };
    let st = state.inner().clone();
    std::thread::spawn(move || {
        let _ = std::fs::remove_dir(&to); // an empty leftover would make the rename fail
        let r: Result<(), String> = if !from.exists() || std::fs::rename(&from, &to).is_ok() {
            Ok(())
        } else {
            match copy_counted(&from, &to) {
                Ok(()) => {
                    let _ = std::fs::remove_dir_all(&from);
                    Ok(())
                }
                Err(e) => {
                    let _ = std::fs::remove_dir_all(&to);
                    Err(format!("Taşınamadı: {e}"))
                }
            }
        };
        if r.is_ok() {
            let _ = st.node.set_dir(target);
            st.settings.lock().unwrap().node.dir = typed;
            let _ = st.save_settings();
        }
        let mut m = MOVE.lock().unwrap();
        m.active = false;
        m.finished = r.is_ok();
        m.error = r.err().unwrap_or_default();
    });
    Ok(())
}

/// The system folder picker (desktop), for the chain data folder. None = cancelled.
#[tauri::command]
async fn pick_folder(app: tauri::AppHandle) -> Result<Option<String>, String> {
    #[cfg(desktop)]
    {
        use tauri_plugin_dialog::DialogExt;
        let (tx, rx) = tokio::sync::oneshot::channel();
        app.dialog().file().pick_folder(move |f| {
            let _ = tx.send(f.and_then(|p| p.into_path().ok()).map(|p| p.to_string_lossy().into_owned()));
        });
        return rx.await.map_err(|e| e.to_string());
    }
    #[cfg(not(desktop))]
    {
        let _ = app;
        Ok(None)
    }
}

#[tauri::command]
fn node_move_view(state: St<'_>) -> (MoveView, NodePrepare) {
    (MOVE.lock().unwrap().clone(), node_prepare_of(&state))
}

/// Fast sync (opt-in): download a recent pruned snapshot and start the built-in node from it.
/// A running node is stopped first (its chain data is in use); on any failure the existing chain data
/// stays as it was.
#[tauri::command]
async fn fastsync_start(state: St<'_>) -> Result<(), String> {
    if orko_grin_core::fastsync::view().active {
        return Err("Hızlı eşitleme zaten çalışıyor.".into());
    }
    let n = state.node.clone();
    if n.is_running() {
        let n2 = n.clone();
        blocking(move || {
            n2.stop(true);
            Ok(())
        })
        .await?;
    }
    let (dir, network) = (n.dir(), n.settings.network);
    orko_grin_core::fastsync::start(dir, network, move || {
        if let Err(e) = n.start() {
            log::warn!("node did not start after fast sync: {e}");
        }
    })
    .map_err(|e| e.to_string())
}

#[tauri::command]
fn fastsync_view() -> orko_grin_core::fastsync::FastView {
    orko_grin_core::fastsync::view()
}

#[tauri::command]
fn fastsync_cancel() {
    orko_grin_core::fastsync::cancel();
}

#[tauri::command]
async fn node_stop(state: St<'_>) -> Result<(), String> {
    // Returns at once: the node finishes the step it is in (on a slow computer validating the chain
    // can take minutes) and closes its database cleanly. The panel shows "stopping" until then.
    state.node.stop(false);
    Ok(())
}

/// Which external node the panel should show right now: the one the open wallet is using, else
/// the best healthy node of the pool.
fn panel_url(state: &AppState) -> String {
    if let Some(o) = state.open.read().unwrap().as_ref() {
        if o.meta.connection != "integrated" {
            return o.wallet.node_in_use();
        }
    }
    let pool = state.settings.lock().unwrap().pool_nodes();
    let probes = state.probes.lock().unwrap();
    pool.iter()
        .filter_map(|u| probes.iter().find(|p| &p.url == u && p.ok))
        .min_by_key(|p| p.latency_ms)
        .map(|p| p.url.clone())
        .or_else(|| pool.first().cloned())
        .unwrap_or_default()
}

// ------------------------------------------------------------------ backup / export / support

/// Days since 1970-01-01 to (year, month, day), proleptic Gregorian.
fn civil(secs: i64) -> (i64, u32, u32, i64) {
    let days = secs.div_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d, secs.rem_euclid(86_400))
}

fn iso(secs: i64) -> String {
    let (y, m, d, s) = civil(secs);
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}", s / 3600, s % 3600 / 60, s % 60)
}

fn stamp() -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    iso(now).replace(['-', ' ', ':'], "")
}

fn csv_field(s: &str) -> String {
    if s.contains(['"', ',', '\n']) { format!("\"{}\"", s.replace('"', "\"\"")) } else { s.to_string() }
}

fn safe_name(s: &str) -> String {
    s.chars().map(|c| if c.is_alphanumeric() || c == '-' { c } else { '_' }).collect()
}

/// Write the transaction history of the open wallet as CSV into the Downloads folder.
#[tauri::command]
async fn export_transactions(app: tauri::AppHandle, state: St<'_>) -> Result<String, String> {
    let o = state.open()?;
    let dir = app.path().download_dir().map_err(|e| e.to_string())?;
    let name = format!("OrkoWallet-{}-{}.csv", safe_name(&o.meta.name), stamp());
    let notes = read_notes(&state, &o.meta.id);
    let path = dir.join(name);
    let p2 = path.clone();
    blocking(move || {
        let mut out = String::from("date,type,amount_grin,fee_grin,confirmed,transaction_id,kernel,note\n");
        for t in o.wallet.transactions(false)? {
            let x = tx_dto(t);
            let sign = if x.incoming { "" } else { "-" };
            let note = notes.get(&x.slate_id).map(|n| if n.starts_with(['=', '+', '-', '@']) { format!("'{n}") } else { n.clone() }).unwrap_or_default();
            let note = note.as_str();
            out.push_str(&format!(
                "{},{},{}{},{},{},{},{},{}\n",
                iso(x.time), csv_field(&x.kind), sign, x.amount, x.fee, x.confirmed, csv_field(&x.slate_id), csv_field(&x.kernel), csv_field(note)
            ));
        }
        std::fs::write(&p2, out)?;
        Ok(())
    })
    .await?;
    Ok(path.to_string_lossy().into_owned())
}

/// Copy the encrypted seed file of the open wallet to the Downloads folder. It is protected by
/// the wallet password and restores the keys; balances come back after a scan.
#[tauri::command]
async fn backup_wallet(app: tauri::AppHandle, state: St<'_>) -> Result<String, String> {
    let o = state.open()?;
    let src = state.wallet_dir(&o.meta.id)?.join("wallet_data").join("wallet.seed");
    let dir = app.path().download_dir().map_err(|e| e.to_string())?.join(format!("OrkoWallet-backup-{}-{}", safe_name(&o.meta.name), stamp()));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    std::fs::copy(&src, dir.join("wallet.seed")).map_err(|e| e.to_string())?;
    let note = "OrkoWallet backup\n\nwallet.seed is the encrypted seed of this wallet. It opens only with the wallet password.\nTo restore: put it in <wallet folder>\\wallet_data\\ (or restore with your 24-word recovery phrase, which is the real backup).\nKeep this folder offline.\n";
    let _ = std::fs::write(dir.join("README.txt"), note);
    Ok(dir.to_string_lossy().into_owned())
}

/// Show the app data folder (logs, settings) in the file manager.
#[tauri::command]
fn open_data_folder(state: St<'_>) {
    let _ = open_with_system(&state.root.to_string_lossy());
}

/// Open a folder or a web address with the system's own handler (Explorer, `open` on macOS, `xdg-open`
/// on Linux). Android has none here: the page opens web addresses through its bridge.
fn open_with_system(target: &str) -> Result<(), String> {
    #[cfg(windows)]
    let prog = Some("explorer");
    #[cfg(target_os = "macos")]
    let prog = Some("open");
    #[cfg(all(unix, not(target_os = "macos"), not(target_os = "android")))]
    let prog = Some("xdg-open");
    #[cfg(target_os = "android")]
    let prog: Option<&str> = None;
    if let Some(p) = prog {
        std::process::Command::new(p).arg(target).spawn().map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Open a transaction kernel in the Grin Scan block explorer (mainnet only), in the default browser.
/// Only a kernel excerpt (hex) is accepted, so the address that is opened is always
/// `https://scan.grin.money/kernel/<hex>` and nothing the UI sends can change the host or add arguments.
/// Returns that address: on Android the page hands it to the system browser (see MainActivity.openUrl).
#[tauri::command]
fn open_kernel(state: St<'_>, kernel: String) -> Result<String, String> {
    if state.settings.lock().unwrap().network != "mainnet" {
        return Err("Kernel explorer is only available on mainnet".into());
    }
    let k = kernel.trim();
    if k.len() < 8 || k.len() > 130 || !k.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err("Not a kernel".into());
    }
    let url = format!("https://scan.grin.money/kernel/{}", k.to_ascii_lowercase());
    open_with_system(&url)?;
    Ok(url)
}

// ------------------------------------------------------------------ node pool

fn is_http_url(u: &str) -> bool {
    (u.starts_with("http://") || u.starts_with("https://")) && u.len() > 10 && !u.contains(char::is_whitespace)
}

#[derive(Serialize)]
struct NodeEntry {
    url: String,
    builtin: bool,
    /// None until the first health check finished.
    ok: Option<bool>,
    latency_ms: u64,
    height: u64,
    error: String,
    in_use: bool,
    /// The user chose this node (see `node_use`).
    preferred: bool,
}

fn node_entries(state: &AppState) -> Vec<NodeEntry> {
    let s = state.settings.lock().unwrap().clone();
    let builtin = builtin_nodes(s.network());
    let in_use = state
        .open
        .read()
        .unwrap()
        .as_ref()
        .filter(|o| o.meta.connection != "integrated")
        .map(|o| o.wallet.node_in_use());
    let probes = state.probes.lock().unwrap();
    s.pool_nodes()
        .into_iter()
        .map(|url| {
            let p = probes.iter().find(|p| p.url == url);
            NodeEntry {
                builtin: builtin.contains(&url),
                ok: p.map(|p| p.ok),
                latency_ms: p.map(|p| p.latency_ms).unwrap_or(0),
                height: p.map(|p| p.height).unwrap_or(0),
                error: p.map(|p| p.error.clone()).unwrap_or_default(),
                in_use: in_use.as_deref() == Some(url.as_str()),
                preferred: s.preferred_node.get(&s.network).map(|p| p == &url).unwrap_or(false),
                url,
            }
        })
        .collect()
}

fn refresh_probes(state: &AppState) {
    let pool = state.settings.lock().unwrap().pool_nodes();
    let res = orko_grin_core::remote::probe_nodes(&pool);
    *state.probes.lock().unwrap() = res;
}

#[tauri::command]
fn nodes_list(state: St<'_>) -> Vec<NodeEntry> {
    node_entries(&state)
}

/// Health-check every node of the pool now (up to 6 s) and return the fresh list.
#[tauri::command]
async fn nodes_probe(state: St<'_>) -> Result<Vec<NodeEntry>, String> {
    let st = state.inner().clone();
    blocking(move || {
        refresh_probes(&st);
        Ok(node_entries(&st))
    })
    .await
}

/// Add a node of the user's own to the pool of this network. It must answer a health check.
#[tauri::command]
async fn node_add(state: St<'_>, url: String) -> Result<Vec<NodeEntry>, String> {
    let url = url.trim().trim_end_matches('/').to_string();
    if !is_http_url(&url) {
        return Err("Node adresi http:// ya da https:// ile başlamalı.".into());
    }
    if state.settings.lock().unwrap().pool_nodes().contains(&url) {
        return Err("Bu node zaten listede.".into());
    }
    let st = state.inner().clone();
    blocking(move || {
        let p = orko_grin_core::remote::probe_nodes(&[url.clone()]).pop().unwrap_or_default();
        if !p.ok {
            anyhow::bail!("Bu adrese ulaşılamadı: {}", p.error);
        }
        {
            let mut s = st.settings.lock().unwrap();
            let net = s.network.clone();
            s.custom_nodes.entry(net).or_default().push(url);
        }
        st.save_settings().map_err(|e| anyhow::anyhow!(e))?;
        refresh_probes(&st);
        Ok(node_entries(&st))
    })
    .await
}

#[tauri::command]
fn node_remove(state: St<'_>, url: String) -> Result<Vec<NodeEntry>, String> {
    {
        let mut s = state.settings.lock().unwrap();
        let net = s.network.clone();
        if let Some(v) = s.custom_nodes.get_mut(&net) {
            v.retain(|u| u != &url);
        }
    }
    state.save_settings()?;
    state.probes.lock().unwrap().retain(|p| p.url != url);
    Ok(node_entries(&state))
}

/// Pick the node this network's wallets use (None = automatic). An open wallet in pool mode
/// switches to it at once; it still fails over to the others if it breaks.
#[tauri::command]
fn node_use(state: St<'_>, url: Option<String>) -> Result<Vec<NodeEntry>, String> {
    {
        let mut s = state.settings.lock().unwrap();
        let net = s.network.clone();
        match &url {
            Some(u) => {
                if !s.pool_nodes().contains(u) {
                    return Err("Bu node listede yok.".into());
                }
                s.preferred_node.insert(net, u.clone());
            }
            None => {
                s.preferred_node.remove(&net);
            }
        }
    }
    state.save_settings()?;
    if let (Some(u), Some(o)) = (&url, state.open.read().unwrap().as_ref()) {
        if o.meta.connection != "integrated" {
            o.wallet.prefer_node(u);
        }
    }
    Ok(node_entries(&state))
}

/// False while the window is minimised or hidden in the tray (see `win-visible`).
static WINDOW_SHOWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Sleep `shown` seconds, or `hidden` seconds while nobody sees the window. Opening it again ends the long
/// pause within two seconds, so the panel is fresh right away.
fn pause_for_window(shown: u64, hidden: u64) {
    let t0 = Instant::now();
    loop {
        std::thread::sleep(Duration::from_secs(1));
        let limit = if WINDOW_SHOWN.load(std::sync::atomic::Ordering::Relaxed) { shown } else { hidden };
        if t0.elapsed() >= Duration::from_secs(limit) {
            return;
        }
    }
}

fn probe_poller(state: Arc<AppState>) {
    std::thread::spawn(move || loop {
        refresh_probes(&state);
        pause_for_window(45, 300);
    });
}

fn remote_poller(state: Arc<AppState>) {
    std::thread::spawn(move || loop {
        if state.node.view().state == "stopped" {
            let url = panel_url(&state);
            let last = state.remote.lock().unwrap().clone();
            let prev = last.view.as_ref().filter(|_| last.url == url).map(|v| (v, last.version.as_str()));
            let res = orko_grin_core::remote::remote_view(&url, 10, prev);
            let mut c = state.remote.lock().unwrap();
            c.url = url;
            c.at = Some(Instant::now());
            match res {
                Ok((v, ver)) => {
                    c.view = Some(v);
                    c.version = ver;
                    c.error.clear();
                }
                Err(e) => c.error = e.to_string(),
            }
        }
        pause_for_window(15, 120);
    });
}

// ------------------------------------------------------------------ tray and desktop notifications

/// Wording of the tray menu and the desktop notifications. The UI reports its language (`ui_lang`);
/// order: tr, en, de, fr, ru, zh. An unknown language falls back to English.
fn say(lang: &str, key: &str) -> &'static str {
    let row: [&'static str; 6] = match key {
        "tray_show" => ["OrkoWallet'i aç", "Open OrkoWallet", "OrkoWallet öffnen", "Ouvrir OrkoWallet", "Открыть OrkoWallet", "打开 OrkoWallet"],
        "tray_quit" => ["Çık", "Quit", "Beenden", "Quitter", "Выход", "退出"],
        "tray_tip" => [
            "OrkoWallet – Grin çalışıyor",
            "OrkoWallet – Grin is running",
            "OrkoWallet – Grin läuft",
            "OrkoWallet – Grin est actif",
            "OrkoWallet – Grin работает",
            "OrkoWallet – Grin 正在运行",
        ],
        "hint_title" => [
            "OrkoWallet arka planda çalışıyor",
            "OrkoWallet keeps running",
            "OrkoWallet läuft im Hintergrund weiter",
            "OrkoWallet reste actif en arrière-plan",
            "OrkoWallet продолжает работать в фоне",
            "OrkoWallet 在后台继续运行",
        ],
        "hint_body" => [
            "Sistem tepsisindeki simgeden açabilir ya da tamamen kapatabilirsin.",
            "Open it from the tray icon, or quit it there.",
            "Öffne es über das Tray-Symbol oder beende es dort.",
            "Ouvrez-le depuis l'icône de la zone de notification, ou quittez-le depuis là.",
            "Откройте его через значок в трее или завершите работу там.",
            "可从托盘图标打开，或在那里退出。",
        ],
        "tor_lost_title" => ["Tor bağlantısı kesildi", "Tor connection lost", "Tor-Verbindung unterbrochen", "Connexion Tor perdue", "Соединение с Tor потеряно", "Tor 连接已断开"],
        "tor_lost_body" => [
            "Adresin şu an ödeme alamıyor. Cüzdan yeniden bağlanmayı deniyor.",
            "Your address cannot receive payments right now. The wallet is trying to reconnect.",
            "Deine Adresse kann gerade keine Zahlungen empfangen. Die Wallet versucht, sich neu zu verbinden.",
            "Votre adresse ne peut pas recevoir de paiements pour le moment. Le portefeuille tente de se reconnecter.",
            "Сейчас адрес не может принимать платежи. Кошелёк пытается переподключиться.",
            "您的地址目前无法收款。钱包正在尝试重新连接。",
        ],
        "tor_back_title" => ["Tor bağlantısı yeniden kuruldu", "Tor connection restored", "Tor-Verbindung wiederhergestellt", "Connexion Tor rétablie", "Соединение с Tor восстановлено", "Tor 连接已恢复"],
        "tor_back_body" => [
            "Adresin yeniden ödeme alabilir.",
            "Your address can receive payments again.",
            "Deine Adresse kann wieder Zahlungen empfangen.",
            "Votre adresse peut de nouveau recevoir des paiements.",
            "Адрес снова может принимать платежи.",
            "您的地址可以再次收款。",
        ],
        "pay_in_title" => ["Ödeme alındı", "Payment received", "Zahlung erhalten", "Paiement reçu", "Платёж получен", "收到付款"],
        "pay_pending" => ["onay bekliyor", "waiting for confirmation", "wartet auf Bestätigung", "en attente de confirmation", "ожидает подтверждения", "等待确认"],
        "pay_conf_title" => ["Ödeme onaylandı", "Payment confirmed", "Zahlung bestätigt", "Paiement confirmé", "Платёж подтверждён", "付款已确认"],
        "sent_conf_title" => [
            "Gönderdiğin ödeme onaylandı",
            "Your payment was confirmed",
            "Deine Zahlung wurde bestätigt",
            "Votre paiement a été confirmé",
            "Ваш платёж подтверждён",
            "您的付款已确认",
        ],
        "locked_body" => [
            "Tutar, cüzdan kilitliyken gösterilmez.",
            "The amount is hidden while the wallet is locked.",
            "Der Betrag wird bei gesperrter Wallet nicht angezeigt.",
            "Le montant est masqué tant que le portefeuille est verrouillé.",
            "Сумма скрыта, пока кошелёк заблокирован.",
            "钱包锁定时不显示金额。",
        ],
        "many_title" => ["Yeni işlemler var", "New transactions", "Neue Transaktionen", "Nouvelles transactions", "Новые транзакции", "有新的交易"],
        "many_body" => [
            "Cüzdanda yeni işlemler görüldü. Ayrıntılar için uygulamayı aç.",
            "New activity in your wallet. Open the app for details.",
            "Neue Aktivität in deiner Wallet. Öffne die App für Details.",
            "Nouvelle activité dans votre portefeuille. Ouvrez l'application pour les détails.",
            "В кошельке новая активность. Откройте приложение, чтобы узнать подробности.",
            "钱包中有新活动。打开应用查看详情。",
        ],
        "test_title" => ["Bildirimler çalışıyor", "Notifications work", "Benachrichtigungen funktionieren", "Les notifications fonctionnent", "Уведомления работают", "通知正常"],
        "test_body" => [
            "Ödeme ve Tor durumu bildirimlerini böyle göreceksin.",
            "This is how payment and Tor status notifications will look.",
            "So sehen Zahlungs- und Tor-Benachrichtigungen aus.",
            "Voici à quoi ressembleront les notifications de paiement et d'état de Tor.",
            "Так будут выглядеть уведомления о платежах и состоянии Tor.",
            "付款和 Tor 状态通知将以这种方式显示。",
        ],
        "disk_title" => ["Disk dolmak üzere", "Disk almost full", "Festplatte fast voll", "Disque presque plein", "Диск почти заполнен", "磁盘即将写满"],
        "disk_body" => [
            "Gömülü node, zincir verisi bozulmasın diye durduruldu. Yer açıp yeniden başlat.",
            "The built-in node was stopped so the chain data stays intact. Free some space and start it again.",
            "Der eingebaute Node wurde angehalten, damit die Chain-Daten intakt bleiben. Schaffe Platz und starte ihn neu.",
            "Le nœud intégré a été arrêté pour protéger les données de la chaîne. Libère de l'espace et redémarre-le.",
            "Встроенный узел остановлен, чтобы данные цепочки не повредились. Освободите место и запустите его снова.",
            "为保护链数据，内置节点已停止。请释放空间后重新启动。",
        ],
        "synced_title" => ["Node senkronize oldu", "Node is in sync", "Node ist synchron", "Le nœud est synchronisé", "Узел синхронизирован", "节点已同步"],
        "synced_body" => [
            "Gömülü node zincirin sonuna ulaştı; cüzdan artık kendi node'unla çalışabilir.",
            "The built-in node has reached the tip of the chain; your wallet can now run on your own node.",
            "Der eingebaute Node hat das Ende der Chain erreicht; deine Wallet kann jetzt mit deinem eigenen Node arbeiten.",
            "Le nœud intégré a atteint le bout de la chaîne ; ton portefeuille peut maintenant utiliser ton propre nœud.",
            "Встроенный узел догнал цепочку; теперь кошелёк может работать через ваш собственный узел.",
            "内置节点已追上链的最新高度；钱包现在可以使用你自己的节点。",
        ],
        _ => ["", "", "", "", "", ""],
    };
    let i = match lang {
        "tr" => 0,
        "de" => 2,
        "fr" => 3,
        "ru" => 4,
        "zh" => 5,
        _ => 1,
    };
    row[i]
}

/// The tray menu entries, kept so their text follows the interface language.
#[cfg(desktop)]
struct TrayItems {
    show: tauri::menu::MenuItem<tauri::Wry>,
    quit: tauri::menu::MenuItem<tauri::Wry>,
}

/// Is the main window on screen (shown and not minimised)? The page stops asking the background while it is not.
#[cfg(desktop)]
static WIN_VISIBLE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Tell the page when the window goes off screen (minimised, hidden to the tray) and when it is back.
#[cfg(desktop)]
fn emit_visibility(app: &tauri::AppHandle) {
    use tauri::Emitter;
    let Some(w) = app.get_webview_window("main") else { return };
    let vis = w.is_visible().unwrap_or(true) && !w.is_minimized().unwrap_or(false);
    if WIN_VISIBLE.swap(vis, std::sync::atomic::Ordering::Relaxed) != vis {
        WINDOW_SHOWN.store(vis, std::sync::atomic::Ordering::Relaxed);
        let _ = app.emit("win-visible", vis);
    }
}

#[cfg(desktop)]
fn show_main(app: &tauri::AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        #[cfg(desktop)]
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
    }
    emit_visibility(app);
}

fn toast(app: &tauri::AppHandle, title: &str, body: &str) {
    use tauri_plugin_notification::NotificationExt;
    if let Err(e) = app.notification().builder().title(title).body(body).show() {
        log::warn!("notification failed: {e}");
    }
}

fn lang_of(state: &AppState) -> String {
    state.ui_lang.lock().unwrap().clone()
}

/// The close button / Alt+F4: hide to the tray when that is on and the tray icon exists (otherwise the
/// window would be gone with no way back). Returns false when the app should really close.
#[cfg(not(desktop))]
fn hide_to_tray(_app: &tauri::AppHandle) -> bool {
    false
}
#[cfg(not(desktop))]
fn on_close_request(_app: &tauri::AppHandle) -> bool {
    false
}
#[cfg(not(desktop))]
fn hide_window(_app: &tauri::AppHandle) {}

/// X button / Alt+F4: with "ask" on, the window stays and the UI shows the quit-or-minimize choice.
/// Returns true when the close must be stopped (hidden to the tray, or the question is on screen).
#[cfg(desktop)]
fn on_close_request(app: &tauri::AppHandle) -> bool {
    use tauri::Emitter;
    let Some(st) = app.try_state::<Arc<AppState>>() else { return false };
    if st.settings.lock().unwrap().close_ask {
        if let Some(w) = app.get_webview_window("main") {
            let _ = w.show();
            let _ = w.unminimize();
            let _ = w.set_focus();
        }
        emit_visibility(app);
        let _ = app.emit("close-ask", ());
        return true;
    }
    hide_to_tray(app)
}

/// Minimize: to the tray when it exists, otherwise to the taskbar.
#[cfg(desktop)]
fn hide_window(app: &tauri::AppHandle) {
    if app.try_state::<TrayItems>().is_none() {
        if let Some(w) = app.get_webview_window("main") {
            let _ = w.minimize();
        }
        emit_visibility(app);
        return;
    }
    let Some(st) = app.try_state::<Arc<AppState>>() else { return };
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.hide();
    }
    emit_visibility(app);
    let first = {
        let mut s = st.settings.lock().unwrap();
        let first = !s.tray_hint_shown;
        s.tray_hint_shown = true;
        first
    };
    if first {
        let _ = st.save_settings();
        let l = lang_of(&st);
        toast(app, say(&l, "hint_title"), say(&l, "hint_body"));
    }
}

#[cfg(desktop)]
fn hide_to_tray(app: &tauri::AppHandle) -> bool {
    let Some(st) = app.try_state::<Arc<AppState>>() else { return false };
    if app.try_state::<TrayItems>().is_none() || !st.settings.lock().unwrap().close_to_tray {
        return false;
    }
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.hide();
    }
    emit_visibility(app);
    let first = {
        let mut s = st.settings.lock().unwrap();
        let first = !s.tray_hint_shown;
        s.tray_hint_shown = true;
        first
    };
    if first {
        let _ = st.save_settings();
        let l = lang_of(&st);
        toast(app, say(&l, "hint_title"), say(&l, "hint_body"));
    }
    true
}

/// The UI tells the Rust side its language: tray menu and tooltip follow it.
#[tauri::command]
fn ui_lang(app: tauri::AppHandle, state: St<'_>, lang: String) {
    *state.ui_lang.lock().unwrap() = lang.clone();
    #[cfg(desktop)]
    {
        if let Some(t) = app.try_state::<TrayItems>() {
            let _ = t.show.set_text(say(&lang, "tray_show"));
            let _ = t.quit.set_text(say(&lang, "tray_quit"));
        }
        if let Some(tray) = app.tray_by_id("main") {
            let _ = tray.set_tooltip(Some(say(&lang, "tray_tip")));
        }
    }
    #[cfg(not(desktop))]
    let _ = &app;
}

#[tauri::command]
fn notify_test(app: tauri::AppHandle, state: St<'_>) {
    let l = lang_of(&state);
    toast(&app, say(&l, "test_title"), say(&l, "test_body"));
}

#[cfg(desktop)]
fn build_tray(app: &mut tauri::App) -> tauri::Result<()> {
    use tauri::menu::{Menu, MenuItem};
    use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
    let show = MenuItem::with_id(app, "show", say("en", "tray_show"), true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", say("en", "tray_quit"), true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show, &quit])?;
    let mut tb = TrayIconBuilder::with_id("main")
        .tooltip(say("en", "tray_tip"))
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, ev| match ev.id.as_ref() {
            "show" => show_main(app),
            "quit" => app.exit(0), // RunEvent::Exit stops the integrated node cleanly
            _ => {}
        })
        .on_tray_icon_event(|tray, ev| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = ev {
                show_main(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon() {
        tb = tb.icon(icon.clone());
    }
    tb.build(app)?;
    app.manage(TrayItems { show, quit });
    Ok(())
}

/// One notification when the built-in node finishes its first sync (it was seen behind, now it is in
/// sync). Restarting an already synced node stays silent.
fn node_watch(app: tauri::AppHandle, state: Arc<AppState>) {
    std::thread::spawn(move || {
        let mut behind = false;
        let mut disk_check = Instant::now();
        loop {
            std::thread::sleep(Duration::from_secs(10));
            let v = state.node.view();
            // A full disk can corrupt the chain data: stop cleanly while there is still room.
            if v.state == "running" && disk_check.elapsed() >= Duration::from_secs(60) {
                disk_check = Instant::now();
                if let Some(gb) = free_gb_for(&state.node.dir()) {
                    if gb < LOW_DISK_GB {
                        state.node.stop_with_note(&format!("Diskte çok az yer kaldı ({gb:.1} GB); zincir verisi bozulmasın diye node durduruldu."));
                        let l = lang_of(&state);
                        toast(&app, say(&l, "disk_title"), say(&l, "disk_body"));
                        continue;
                    }
                }
            }
            if v.state != "running" {
                if v.state == "stopped" || v.state == "failed" {
                    behind = false;
                }
                continue;
            }
            // Ignore the first moments of a start (no peers yet = not known whether it is behind).
            if !v.synced && v.header.height > 0 && v.header.height > v.block.height + 5 {
                behind = true;
            } else if v.synced && behind {
                behind = false;
                if state.settings.lock().unwrap().notify_payments {
                    let l = lang_of(&state);
                    toast(&app, say(&l, "synced_title"), say(&l, "synced_body"));
                }
            }
        }
    });
}

/// Watches the open wallet for things worth a desktop notification: a payment that arrives or gets
/// confirmed, and the Tor address going down or coming back. It runs here, not in the page, so it keeps
/// working while the window is hidden in the tray. Amounts are left out while the wallet is locked.
fn notifier(app: tauri::AppHandle, state: Arc<AppState>) {
    use std::sync::atomic::Ordering::Relaxed;
    std::thread::spawn(move || {
        let mut wid = String::new();
        let mut seen: Option<HashMap<u32, bool>> = None; // transaction id -> confirmed
        let mut was_ok = false;
        let mut down_since: Option<Instant> = None;
        let mut told_down = false;
        let mut last_refresh = Instant::now();
        let mut last_tip = 0u64;
        let mut last_tip_check = Instant::now();
        // A payment is on its way to its first confirmation: look more often until it is there.
        let mut waiting_now = false;
        loop {
            std::thread::sleep(Duration::from_secs(if waiting_now { 5 } else { 10 }));
            let Some(ow) = state.open.read().unwrap().clone() else {
                seen = None;
                wid.clear();
                was_ok = false;
                down_since = None;
                told_down = false;
                continue;
            };
            if ow.meta.id != wid {
                wid = ow.meta.id.clone();
                seen = None;
                was_ok = false;
                down_since = None;
                told_down = false;
                last_refresh = Instant::now();
            }
            let (want_pay, want_tor, min_conf) = {
                let s = state.settings.lock().unwrap();
                (s.notify_payments, s.notify_tor, s.send.min_confirmations.clamp(1, 10))
            };
            let l = lang_of(&state);

            // Tor: gone for a minute = tell once; back = tell once. A short restart stays silent.
            let ok = matches!(ow.wallet.tor_status(), Some(TorStatus::Ready)) && state.reachable.load(Relaxed);
            if ow.wallet.tor_is_off() {
                // Slatepack only: Tor is off on purpose, nothing to tell.
                was_ok = false;
                down_since = None;
                told_down = false;
            } else if ok {
                if told_down && want_tor {
                    toast(&app, say(&l, "tor_back_title"), say(&l, "tor_back_body"));
                }
                told_down = false;
                down_since = None;
                was_ok = true;
            } else if was_ok {
                let t0 = *down_since.get_or_insert_with(Instant::now);
                if !told_down && t0.elapsed() >= Duration::from_secs(60) {
                    told_down = true;
                    if want_tor {
                        toast(&app, say(&l, "tor_lost_title"), say(&l, "tor_lost_body"));
                    }
                }
            }

            // With the window hidden the page does not refresh the wallet from the node, so do it here.
            let scanning = state.scan.lock().unwrap().active;
            // Android: the page's timers are paused once the app is in the background and the webview does
            // not report that, so refresh from here on a timer (a minute) whatever the window says.
            let window_idle = cfg!(target_os = "android")
                || app
                    .get_webview_window("main")
                    .map(|w| !w.is_visible().unwrap_or(true) || w.is_minimized().unwrap_or(false))
                    .unwrap_or(true);
            if window_idle && !scanning && last_refresh.elapsed() >= Duration::from_secs(60) {
                last_refresh = Instant::now();
                let _ = ow.wallet.balance(min_conf);
            }

            // The wallet's own records, read once per round (and again only after a refresh from the node).
            let read_list = || ow.wallet.transactions(false).ok().map(|v| v.into_iter().map(tx_dto).collect::<Vec<TxDto>>());
            let mut list = read_list();

            // Follow the chain closely, whatever the window does: one small request for the tip. A new block, or a
            // payment still waiting for its first confirmation, means "ask the node now": confirmations, and money
            // another copy of this wallet spent, then show within seconds instead of at the next slow refresh.
            // The page repaints from the wallet's own records when told. How often: every 10 s when nothing waits
            // (20 s on a phone, to spare the battery and the public nodes), every 5 s (10 s) while a payment waits.
            let android = cfg!(target_os = "android");
            let gap = match (waiting_now, android) {
                (true, false) => 5,
                (true, true) => 10,
                (false, false) => 10,
                (false, true) => 20,
            };
            if !scanning && last_tip_check.elapsed() + Duration::from_millis(500) >= Duration::from_secs(gap) {
                use tauri::Emitter;
                last_tip_check = Instant::now();
                // Waiting = posted or received, not yet in a block, and recent. A transaction that was never finished
                // (an unanswered Slatepack, an abandoned payment) must not keep the fast pace for ever.
                let recent = now_secs() as i64 - 3 * 3600;
                let waiting = list
                    .iter()
                    .flatten()
                    .any(|t| !t.confirmed && !t.cancelled && (t.incoming || t.finalized) && t.time > recent);
                waiting_now = waiting;
                let tip = ow.wallet.node_tip();
                let new_block = matches!(tip, Some(h) if h != last_tip);
                if let Some(h) = tip {
                    last_tip = h;
                }
                if new_block || (waiting && last_refresh.elapsed() >= Duration::from_secs(20)) {
                    last_refresh = Instant::now();
                    let _ = ow.wallet.balance(min_conf);
                    // Coins another copy of this wallet spent: noticing them starts the short scan for the change
                    // that came back, without waiting for the page to ask.
                    let _ = elsewhere_entries(&state, &ow);
                    let _ = app.emit("wallet-changed", ());
                    list = read_list();
                }
            }

            // Payments.
            let Some(list) = list else { continue };
            let now: HashMap<u32, bool> = list.iter().map(|t| (t.id, t.confirmed)).collect();
            if let Some(prev) = &seen {
                if want_pay && !scanning {
                    let mut events: Vec<(&'static str, String, String)> = Vec::new();
                    let locked = state.locked.load(Relaxed);
                    for t in list.iter().filter(|t| !t.cancelled) {
                        let amount = if locked { say(&l, "locked_body").to_string() } else { format!("{}{} ツ", if t.incoming { "+" } else { "−" }, t.amount) };
                        match prev.get(&t.id) {
                            None if t.incoming => events.push((
                                "pay_in_title",
                                say(&l, "pay_in_title").to_string(),
                                if locked { amount } else { format!("{amount} · {}", say(&l, "pay_pending")) },
                            )),
                            Some(false) if t.confirmed => events.push((
                                if t.incoming { "pay_conf_title" } else { "sent_conf_title" },
                                say(&l, if t.incoming { "pay_conf_title" } else { "sent_conf_title" }).to_string(),
                                amount,
                            )),
                            _ => {}
                        }
                    }
                    if events.len() > 3 {
                        toast(&app, say(&l, "many_title"), say(&l, "many_body"));
                    } else {
                        for (_, title, body) in events {
                            toast(&app, &title, &body);
                        }
                    }
                }
            }
            seen = Some(now);
        }
    });
}

// ------------------------------------------------------------------ main

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Do not let Windows throttle the wallet (and the tor it runs) while its window is hidden in the tray.
    #[cfg(windows)]
    orko_grin_core::tor::opt_out_of_throttling(std::ptr::null_mut());
    let mut builder = tauri::Builder::default();
    // One copy only: a second launch would start a second Tor on the same wallet folder and fail
    // ("another Tor process is running with the same data directory"). It focuses the first window
    // instead. Portable/test copies (ORKOWALLET_DATA) are separate on purpose and skip this.
    #[cfg(desktop)]
    if std::env::var_os("ORKOWALLET_DATA").is_none() {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            use tauri::Manager;
            accept_link_args(app, &args);
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.unminimize();
                let _ = w.show();
                let _ = w.set_focus();
            }
            emit_visibility(app);
        }));
    }
    #[cfg(desktop)]
    {
        builder = builder.plugin(tauri_plugin_dialog::init());
    }
    builder
        .plugin(tauri_plugin_notification::init())
        .on_window_event(|window, event| {
            // Minimise and restore show up as a resize, a move or a focus change.
            #[cfg(desktop)]
            if window.label() == "main"
                && matches!(event, tauri::WindowEvent::Resized(_) | tauri::WindowEvent::Moved(_) | tauri::WindowEvent::Focused(_))
            {
                emit_visibility(window.app_handle());
            }
            // Alt+F4 and the system close: hide to the tray when that is switched on.
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                if window.label() == "main" && on_close_request(window.app_handle()) {
                    api.prevent_close();
                }
            }
        })
        .setup(|app| {
            // Portable / test mode: ORKOWALLET_DATA moves wallets, settings, node data and the
            // browser profile to one folder, so a second copy never touches the normal one.
            let custom = std::env::var_os("ORKOWALLET_DATA").map(PathBuf::from);
            let root = match &custom {
                Some(p) => p.clone(),
                None => app.path().app_data_dir()?,
            };
            std::fs::create_dir_all(&root)?;
            {
                #[allow(unused_mut)]
                let mut w = tauri::WebviewWindowBuilder::new(app, "main", tauri::WebviewUrl::App("index.html".into()))
                    .enable_clipboard_access() // the Paste buttons work without a browser prompt
                    .title("OrkoWallet – Grin");
                #[cfg(desktop)]
                {
                    w = w.inner_size(1180.0, 740.0).min_inner_size(480.0, 600.0).decorations(false).shadow(true).center();
                }
                if let Some(p) = &custom {
                    w = w.data_directory(p.join("webview"));
                }
                w.build()?;
            }
            let mut settings: AppSettings = std::fs::read_to_string(root.join("settings.json"))
                .ok()
                .and_then(|t| serde_json::from_str(&t).ok())
                .unwrap_or_default();
            trash_purge_old(&root);
            // Wallets deleted last session (their folders were locked then).
            for p in std::mem::take(&mut settings.pending_delete) {
                let p = PathBuf::from(p);
                if p.starts_with(root.join("wallets")) {
                    let _ = std::fs::remove_dir_all(p);
                }
            }
            let exe_dir = std::env::current_exe().ok().and_then(|p| p.parent().map(PathBuf::from));
            let tor_bundle = find_tor(app.path().resource_dir()?, exe_dir);
            if !tor_bundle.present() {
                log::warn!("the bundled Tor files are missing; wallets use the built-in Arti until they are back");
            }
            let mut log = grin_util::logger::LoggingConfig::default();
            log.log_file_path = root.join("orkowallet.log").to_string_lossy().into_owned();
            log.log_to_file = true;
            log.stdout_log_level = log::Level::Warn;
            log.file_log_level = log::Level::Info;
            grin_util::init_logger(Some(log), None);
            let network = settings.network();
            orko_grin_core::select_network(network);
            let (api_port, p2p_port) = NodeSettings::default_ports(network);
            let node = Arc::new(IntegratedNode::new(NodeSettings {
                network,
                dir: root.join("node").join(net_name(network)),
                api_port,
                p2p_port,
                peers: settings.node.peers.lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect(),
                only_these_peers: settings.node.only_peers,
                archive: settings.node.archive,
                light: settings.node.light,
                public: settings.node.public,
            }));
            if !settings.node.dir.trim().is_empty() {
                let _ = node.set_dir(Some(PathBuf::from(settings.node.dir.trim()).join(net_name(network))));
            }
            if settings.node.autostart {
                if let Err(e) = node.start() {
                    log::error!("integrated node autostart failed: {e}");
                }
            }
            let state = Arc::new(AppState {
                root,
                tor_bundle,
                settings: Mutex::new(settings),
                open: RwLock::new(None),
                tor_ready_at: Mutex::new(None),
                node,
                remote: Mutex::new(RemoteCache::default()),
                scan: Mutex::new(ScanState::default()),
                probes: Mutex::new(Vec::new()),
                locked: std::sync::atomic::AtomicBool::new(false),
                reachable: std::sync::atomic::AtomicBool::new(false),
                jobs: Mutex::new(HashMap::new()),
                jobs_stop: std::sync::atomic::AtomicBool::new(false),
                jobs_active: std::sync::atomic::AtomicUsize::new(0),
                guard: Mutex::new((0, Instant::now())),
                ui_lang: Mutex::new("en".into()),
                elsewhere_at: std::sync::atomic::AtomicU64::new(0),
            });
            let _ = state.save_settings();
            probe_poller(state.clone());
            remote_poller(state.clone());
            app.manage(state.clone());
            #[cfg(desktop)]
            if let Err(e) = build_tray(app) {
                log::warn!("tray icon unavailable: {e}"); // the close button then really closes
            }
            accept_link_args(app.handle(), &std::env::args().collect::<Vec<_>>());
            node_watch(app.handle().clone(), state.clone());
            notifier(app.handle().clone(), state);
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            status,
            save_settings,
            switch_network,
            wallet_create,
            wallet_restore,
            wallet_import,
            wallet_open,
            wallet_close,
            app_shutdown,
            tor_mode,
            win_min,
            win_max,
            win_drag,
            win_close,
            close_choice,
            ui_lang,
            notify_test,
            wallet_update,
            wallet_delete,
            wallet_remove,
            tor_diagnose,
            trash_list,
            trash_restore,
            trash_purge,
            repair_restart,
            saved_slatepack,
            change_password,
            show_phrase,
            accounts,
            account_create,
            account_hide,
            account_set,
            overview,
            transactions,
            payment_proof,
            repost,
            cancel_tx,
            rescan,
            tor_status,
            tor_apply,
            check_address,
            ping,
            send,
            process_slatepack,
            scan_progress,
            scan_status,
            verify_password,
            send_jobs,
            max_sendable,
            export_transactions,
            backup_wallet,
            open_data_folder,
            open_kernel,
            set_locked,
            set_protected,
            nodes_list,
            nodes_probe,
            node_add,
            node_remove,
            node_use,
            address_qr,
            node_view,
            node_start,
            fastsync_start,
            node_prepare,
            grin_price,
            contacts_list,
            contact_save,
            contact_remove,
            tx_notes,
            tx_note_set,
            backup_ack,
            update_check,
            open_release,
            invoice_create,
            invoice_read,
            invoice_pay,
            send_preview,
            verify_proof,
            view_key,
            view_scan,
            watches_list,
            watch_add,
            watch_remove,
            watch_rename,
            watch_scan,
            watch_progress,
            outputs_list,
            slatepack_save,
            qr_decode,
            take_link,
            grin_links,
            settings_export,
            settings_import,
            node_set_dir,
            node_move_dir,
            node_move_view,
            pick_folder,
            fastsync_view,
            fastsync_cancel,
            node_stop
        ])
        .build(tauri::generate_context!())
        .expect("error while building the app")
        .run(|app, event| {
            // Close the chain cleanly however the app ends.
            if let tauri::RunEvent::Exit = event {
                if let Some(st) = app.try_state::<Arc<AppState>>() {
                    st.node.stop(true);
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(desktop)]
    #[test]
    fn bundled_tor_is_found_before_anything_else() {
        let root = std::env::temp_dir().join(format!("orko-find-tor-{}", std::process::id()));
        let (res, exe) = (root.join("res"), root.join("exe"));
        let name = if cfg!(windows) { "tor.exe" } else { "tor" };
        let put = |dir: PathBuf| {
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(name), b"x").unwrap();
        };
        // Only the inner folder next to the program, then the full one, then the packaged one: the best wins.
        put(exe.join("tor"));
        assert_eq!(find_tor(res.clone(), Some(exe.clone())).dir, exe);
        put(exe.join("tor").join("tor"));
        assert_eq!(find_tor(res.clone(), Some(exe.clone())).dir, exe.join("tor"));
        put(res.join("tor").join("tor"));
        assert_eq!(find_tor(res.clone(), Some(exe.clone())).dir, res.join("tor"));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    #[ignore = "needs the internet"]
    fn price_sources_answer() {
        for (name, m) in [("orkoswap", fetch_ticker()), ("coingecko", fetch_coingecko()), ("cmc", fetch_cmc())] {
            let m = match m {
                Ok(m) => m,
                Err(e) if name != "orkoswap" => {
                    println!("{name} unreachable here (the app falls back to Orkoswap and says so): {e}");
                    continue;
                }
                Err(e) => panic!("{name}: {e}"),
            };
            println!("{name}: {m:?}");
            assert!(m.get("usdt").map(|p| p.0 > 0.0).unwrap_or(false), "{name} has no usdt price");
            assert!(m.get("btc").map(|p| p.0 > 0.0).unwrap_or(false), "{name} has no btc price");
        }
    }

    #[test]
    fn a_refused_price_source_keeps_its_last_reading() {
        use std::cell::Cell;
        let (calls, up) = (Cell::new(0), Cell::new(true));
        let fetch = |src: &str| -> anyhow::Result<Prices> {
            calls.set(calls.get() + 1);
            if src == "coingecko" && !up.get() {
                anyhow::bail!("status code 429");
            }
            Ok(HashMap::from([("btc".to_string(), (if src == "coingecko" { 2.0 } else { 1.0 }, false))]))
        };
        let ago = |secs| Instant::now().checked_sub(Duration::from_secs(secs));
        let mut b = PriceBook::default();
        assert_eq!(b.price("coingecko", &fetch).unwrap().0, "coingecko");
        b.price("coingecko", &fetch);
        assert_eq!(calls.get(), 1, "a fresh reading is not asked again");
        // Five minutes later the source refuses: its last reading stays, and it is not asked again at once.
        up.set(false);
        let Some(t) = ago(400) else { return };
        b.good.get_mut("coingecko").unwrap().0 = t;
        assert_eq!(b.price("coingecko", &fetch).unwrap().0, "coingecko");
        assert_eq!(b.price("coingecko", &fetch).unwrap().0, "coingecko");
        assert_eq!(calls.get(), 2);
        // Nothing to show from the source: Orkoswap, until the source answers again a minute later.
        b.good.clear();
        assert_eq!(b.price("coingecko", &fetch).unwrap().0, "orkoswap");
        up.set(true);
        b.failed.insert("coingecko", t);
        assert_eq!(b.price("coingecko", &fetch).unwrap().0, "coingecko");
    }

    #[test]
    fn cmc_quotes_are_read_in_both_shapes() {
        let a = serde_json::json!({"data": [{"id": 3709, "quotes": [{"name": "1", "price": 2.9e-7}, {"name": "2781", "price": 0.016}]}]});
        let m = cmc_prices(&a);
        assert_eq!(m.get("btc").map(|p| p.0), Some(2.9e-7));
        assert_eq!(m.get("usdt").map(|p| p.0), Some(0.016));
        let b = serde_json::json!({"data": {"quote": {"USD": {"price": 0.02}, "BTC": {"price": 3e-7}}}});
        let m = cmc_prices(&b);
        assert_eq!(m.get("usdt").map(|p| p.0), Some(0.02));
        assert_eq!(m.get("btc").map(|p| p.0), Some(3e-7));
        assert!(cmc_prices(&serde_json::json!({"status": "error"})).is_empty());
    }

    #[test]
    fn grin_links_are_parsed_strictly() {
        assert_eq!(parse_grin_link("grin:grin1abc?amount=5.5"), Some(("grin1abc".into(), "5.5".into())));
        assert_eq!(parse_grin_link("grin://tgrin1xyz/"), Some(("tgrin1xyz".into(), String::new())));
        assert_eq!(parse_grin_link("grin:grin1abc?amount=5;rm"), Some(("grin1abc".into(), String::new())));
        assert_eq!(parse_grin_link("grin:http://evil"), None);
        assert_eq!(parse_grin_link("grin:grin1a b"), None);
    }

    #[test]
    fn versions_compare_by_number() {
        assert!(version_tuple("v0.3.10") > version_tuple("0.3.2"));
        assert!(version_tuple("0.3.2") <= version_tuple(env!("CARGO_PKG_VERSION")));
        assert!(version_tuple("1.0.0-beta") > version_tuple("0.9.9"));
    }

    #[test]
    fn qr_codes_are_read_from_pictures() {
        use base64::Engine;
        let text = "grin1tzlscdyzl0pgns8rw9sl7q9wqptftjez2xsdrszj9se4vmvwj8wqajj4yz";
        let code = qrcode::QrCode::new(text.as_bytes()).unwrap();
        let (n, colors) = (code.width(), code.to_colors());
        let (scale, quiet) = (6, 4);
        let side = (n + 2 * quiet) * scale;
        let mut px = vec![255u8; side * side];
        for y in 0..n {
            for x in 0..n {
                if colors[y * n + x] == qrcode::Color::Dark {
                    for dy in 0..scale {
                        for dx in 0..scale {
                            px[((y + quiet) * scale + dy) * side + (x + quiet) * scale + dx] = 0;
                        }
                    }
                }
            }
        }
        let b64 = base64::engine::general_purpose::STANDARD.encode(&px);
        assert_eq!(qr_decode(side, side, b64).unwrap(), text);
        let blank = base64::engine::general_purpose::STANDARD.encode(vec![255u8; 100 * 100]);
        assert!(qr_decode(100, 100, blank).is_err());
        assert!(qr_decode(10, 10, "AAAA".into()).is_err(), "size mismatch refused");
    }
}
