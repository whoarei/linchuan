mod api;
pub mod assistance;
mod browser_https;
mod conversations;
mod discovery;
pub mod files;
mod groups;
mod identity;
mod model;
mod names;
mod preferences;
pub mod receive_conflicts;
pub mod receiving;
mod scan;
pub mod scan_archive;
pub mod storage;
mod store;
mod transport;
pub mod updates;
use model::*;
pub use model::{Bootstrap, Info, VERSION};
use std::{
    net::Ipv4Addr,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::{broadcast, Mutex, Semaphore};
const MAX_STREAMS: usize = 8;
const PREFERRED_HTTP_PORTS: [u16; 15] = [
    51515, 52525, 53535, 54545, 55555, 56565, 57575, 58585, 59595, 60606, 61616, 62626, 63636,
    64646, 65432,
];

async fn bind_http_listener() -> std::io::Result<tokio::net::TcpListener> {
    for port in PREFERRED_HTTP_PORTS {
        match tokio::net::TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)).await {
            Ok(listener) => return Ok(listener),
            Err(error) => match error.kind() {
                std::io::ErrorKind::AddrInUse | std::io::ErrorKind::PermissionDenied => continue,
                _ => return Err(error),
            },
        }
    }
    tokio::net::TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).await
}

fn pairing_code() -> String {
    format!("{:06}", uuid::Uuid::new_v4().as_u128() % 1_000_000)
}

pub struct Options {
    pub directory: PathBuf,
    pub name: Option<String>,
    pub discovery: bool,
    pub screen_sharing: bool,
}
impl Options {
    pub fn new(directory: PathBuf) -> Self {
        Self {
            directory,
            name: None,
            discovery: true,
            screen_sharing: false,
        }
    }
}
struct Inner {
    config: Mutex<Config>,
    device_id: String,
    identity: ed25519_dalek::SigningKey,
    store: store::Store,
    committed: std::sync::Mutex<State>,
    directory: PathBuf,
    work: PathBuf,
    _run_lock: std::fs::File,
    pub port: u16,
    token: String,
    code: String,
    browser_https: Option<BrowserAccess>,
    pub state: Mutex<State>,
    events: broadcast::Sender<()>,
    client: reqwest::Client,
    streams: Arc<Semaphore>,
    space: storage::SpaceBudget,
    space_leases: std::sync::Mutex<std::collections::HashMap<String, storage::Reservation>>,
    mdns: std::sync::Mutex<Option<mdns_sd::ServiceDaemon>>,
    stop: tokio::sync::watch::Sender<bool>,
    sources: std::sync::Mutex<std::collections::HashMap<String, (StoredFile, u64)>>,
    file_io: std::sync::RwLock<Option<files::PlatformFiles>>,
    outgoing: Semaphore,
    publishing_replacement: Mutex<()>,
    assistance: Option<Mutex<assistance::Sessions>>,
    scan: scan::Pages,
}
#[derive(Clone)]
pub struct App(Arc<Inner>);
impl App {
    pub async fn start(options: Options) -> anyhow::Result<Self> {
        tokio::fs::create_dir_all(&options.directory).await?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tokio::fs::set_permissions(&options.directory, std::fs::Permissions::from_mode(0o700))
                .await?;
        }
        let fallback = if !options.directory.join("linchuan.db").exists() {
            match tokio::fs::read(options.directory.join("device.json")).await {
                Ok(bytes) => serde_json::from_slice(&bytes)?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => default_config(),
                Err(e) => return Err(e.into()),
            }
        } else {
            default_config()
        };
        let directory = options.directory.clone();
        let name = options.name.map(|n| clean_name(&n)).transpose()?;
        let (store, config, key) =
            tokio::task::spawn_blocking(move || store::Store::open(&directory, fallback, name))
                .await??;
        let identity = identity::signing_key(&key)?;
        let mut restored = store.load(config.id.clone()).await?;
        restored.profiles.insert(
            config.id.clone(),
            Device {
                id: config.id.clone(),
                name: config.name.clone(),
                platform: platform().into(),
                kind: "local".into(),
                host_device_id: config.id.clone(),
                public_key: hex::encode(identity.verifying_key().to_bytes()),
                capabilities: capabilities_with_assistance(options.screen_sharing),
                address: String::new(),
                last_seen: now(),
            },
        );
        tokio::fs::create_dir_all(options.directory.join("files")).await?;
        let temporary = options.directory.join("temporary");
        tokio::fs::create_dir_all(&temporary).await?;
        // An active instance must never lose its files when another instance starts.
        for entry in std::fs::read_dir(&temporary)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            if let Ok(lock) = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(entry.path().join(".active"))
            {
                if try_run_lock(&lock).is_ok() {
                    drop(lock);
                    let _ = tokio::fs::remove_dir_all(entry.path()).await;
                }
            }
        }
        let work = temporary.join(uid());
        tokio::fs::create_dir_all(&work).await?;
        let run_lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(work.join(".active"))?;
        try_run_lock(&run_lock)?;
        let (events, _) = broadcast::channel(128);
        let (stop, _) = tokio::sync::watch::channel(false);
        let code = pairing_code();
        let browser_https = if options.screen_sharing {
            match browser_https::Server::load(&options.directory, &code).await {
                Ok(server) => server,
                Err(error) => {
                    eprintln!("Browser HTTPS unavailable: {error}");
                    None
                }
            }
        } else {
            None
        };
        // Let an explicitly configured HTTPS port take precedence over an HTTP preference.
        let listener = bind_http_listener().await?;
        let port = listener.local_addr()?.port();
        let app = Self(Arc::new(Inner {
            device_id: config.id.clone(),
            identity,
            store,
            committed: std::sync::Mutex::new(restored.clone()),
            config: Mutex::new(config),
            directory: options.directory,
            work,
            _run_lock: run_lock,
            port,
            token: secret(),
            code,
            browser_https: browser_https.as_ref().map(|server| server.access.clone()),
            state: Mutex::new(restored),
            events,
            client: reqwest::Client::builder()
                .connect_timeout(std::time::Duration::from_secs(5))
                .redirect(reqwest::redirect::Policy::none())
                .no_proxy()
                .build()?,
            streams: Arc::new(Semaphore::new(MAX_STREAMS)),
            space: storage::SpaceBudget::default(),
            space_leases: std::sync::Mutex::new(std::collections::HashMap::new()),
            mdns: std::sync::Mutex::new(None),
            stop,
            sources: std::sync::Mutex::new(std::collections::HashMap::new()),
            file_io: std::sync::RwLock::new(None),
            outgoing: Semaphore::new(4),
            publishing_replacement: Mutex::new(()),
            assistance: options.screen_sharing.then(Mutex::default),
            scan: scan::Pages::default(),
        }));
        app.recover_receive_outputs()
            .await
            .map_err(anyhow::Error::msg)?;
        {
            let mut state = app.0.state.lock().await;
            app.commit(&mut state).await?;
        }
        {
            let mut state = app.0.state.lock().await;
            if let Some(local) = state.profiles.get_mut(&app.0.device_id) {
                local.address = addresses(app.0.port)[0].clone();
            }
            app.commit(&mut state).await?;
        }
        if let Some(server) = browser_https {
            server.start(app.clone())?;
        }
        let router = api::router(app.clone(), false);
        let mut shutdown = app.0.stop.subscribe();
        tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .with_graceful_shutdown(async move {
                let _ = shutdown.changed().await;
            })
            .await;
        });
        if options.discovery {
            if let Err(error) = discovery::start(app.clone()).await {
                eprintln!("Device discovery unavailable: {error}");
            }
        }
        let sweeper = app.clone();
        tokio::spawn(async move {
            let mut stop = sweeper.0.stop.subscribe();
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
            loop {
                tokio::select! {
                    _ = stop.changed() => break,
                    _ = interval.tick() => sweeper.sweep().await,
                }
            }
        });
        Ok(app)
    }
    async fn commit(&self, state: &mut State) -> Result<(), api::Error> {
        self.commit_with_receive_directory(state, None).await
    }
    async fn commit_with_receive_directory(
        &self,
        state: &mut State,
        receive_directory: Option<(String, String)>,
    ) -> Result<(), api::Error> {
        for transfer in state.transfers.values_mut() {
            if transfer.incoming_remote && transfer.view.terminal() && transfer.reserved > 0 {
                let used: u64 = transfer
                    .files
                    .iter()
                    .filter(|f| f.cached() && f.available())
                    .filter(|f| f.cached())
                    .map(|f| f.meta.size)
                    .sum();
                state.reserved = state
                    .reserved
                    .saturating_sub(transfer.reserved.saturating_sub(used));
                transfer.reserved = used;
            }
        }
        state.link_conversations(&self.0.device_id);
        match self.0.store.save(state.clone(), receive_directory).await {
            Ok(()) => {
                {
                    let mut leases = self.0.space_leases.lock().unwrap();
                    for t in state.transfers.values().filter(|t| t.view.terminal()) {
                        leases.remove(&format!("incoming:{}", t.view.id));
                        if t.view.status != "completed" {
                            leases.remove(&format!("export:{}", t.view.id));
                        }
                    }
                    for d in state.drafts.values().filter(|d| d.sent) {
                        leases.remove(&format!("draft:{}", d.id));
                    }
                    leases.retain(|_, lease| !lease.finished());
                }
                // Active tasks stay cached; old completed history remains queryable in SQLite.
                if state.transfers.len() > 500 {
                    let mut finished: Vec<_> = state
                        .transfers
                        .values()
                        .filter(|t| t.view.terminal())
                        .map(|t| (t.view.created_at, t.view.id.clone()))
                        .collect();
                    finished.sort();
                    for (_, id) in finished.into_iter().take(state.transfers.len() - 500) {
                        state.transfers.remove(&id);
                    }
                }
                *self
                    .0
                    .committed
                    .lock()
                    .map_err(|_| api::Error::bad("存储状态异常"))? = state.clone();
                Ok(())
            }
            Err(error) => {
                let drafts = std::mem::take(&mut state.drafts);
                let tickets = std::mem::take(&mut state.tickets);
                let attempts = std::mem::take(&mut state.attempts);
                let mut restored = self
                    .0
                    .committed
                    .lock()
                    .map_err(|_| api::Error::bad("存储状态异常"))?
                    .clone();
                let old_budget: u64 = restored
                    .drafts
                    .values()
                    .filter(|d| !d.sent)
                    .flat_map(|d| &d.files)
                    .filter(|f| f.cached())
                    .map(|f| f.meta.size)
                    .sum();
                let new_budget: u64 = drafts
                    .values()
                    .filter(|d| !d.sent)
                    .flat_map(|d| &d.files)
                    .filter(|f| f.cached())
                    .map(|f| f.meta.size)
                    .sum();
                restored.reserved = restored.reserved.saturating_sub(old_budget) + new_budget;
                restored.drafts = drafts;
                restored.tickets = tickets;
                restored.attempts = attempts;
                *state = restored;
                Err(api::Error::storage(error.to_string()))
            }
        }
    }
    async fn cache_transfer(&self, id: &str) -> Result<(), api::Error> {
        if self
            .0
            .state
            .lock()
            .await
            .transfers
            .get(id)
            .is_some_and(|t| !t.view.terminal())
        {
            return Ok(());
        }
        if let Some(mut t) = self
            .0
            .store
            .transfer(id.into())
            .await
            .map_err(|e| api::Error::storage(e.to_string()))?
        {
            let mut state = self.0.state.lock().await;
            if let Some(previous) = state.transfers.get(id) {
                t.peer_token = previous.peer_token.clone();
            }
            state.transfers.insert(id.into(), t);
        }
        Ok(())
    }
    async fn signed(&self, payload: serde_json::Value) -> SignedEnvelope {
        identity::sign(&self.0.identity, &self.0.device_id, payload)
    }
    async fn remember_peer(&self, device: Device) -> Result<(), api::Error> {
        let mut state = self.0.state.lock().await;
        if let Some(existing) = state.profiles.get(&device.id) {
            if !existing.public_key.is_empty() && existing.public_key != device.public_key {
                return Err(api::Error::bad("设备身份密钥发生变化，拒绝覆盖"));
            }
        }
        state.profiles.insert(device.id.clone(), device.clone());
        state.peers.insert(device.id.clone(), device);
        self.commit(&mut state).await?;
        drop(state);
        self.notify();
        Ok(())
    }
    pub async fn info(&self) -> Info {
        let config = self.0.config.lock().await.clone();
        Info {
            id: config.id,
            name: config.name,
            platform: platform().into(),
            version: VERSION.into(),
            protocol: 1,
            addresses: addresses(self.0.port),
            public_key: hex::encode(self.0.identity.verifying_key().to_bytes()),
            capabilities: capabilities_with_assistance(self.0.assistance.is_some()),
        }
    }
    pub fn bootstrap(&self) -> Bootstrap {
        Bootstrap {
            address: format!("http://127.0.0.1:{}", self.0.port),
            token: self.0.token.clone(),
            pairing_code: self.0.code.clone(),
            browser_https: self.0.browser_https.clone(),
        }
    }
    pub fn stop(&self) {
        let _ = self.0.stop.send(true);
        if let Ok(daemon) = self.0.mdns.lock() {
            if let Some(daemon) = daemon.as_ref() {
                let _ = daemon.shutdown();
            }
        }
    }
    pub async fn has_active_work(&self) -> bool {
        let state = self.0.state.lock().await;
        self.0.streams.available_permits() < MAX_STREAMS
            || state.transfers.values().any(|transfer| {
                matches!(transfer.view.status.as_str(), "accepted" | "transferring")
            })
    }
    pub async fn active_file_operation(&self) -> Result<tokio::sync::SemaphorePermit<'_>, String> {
        self.0.streams.acquire().await.map_err(|e| e.to_string())
    }
    fn notify(&self) {
        let _ = self.0.events.send(());
    }
    async fn principal(&self, token: &str) -> Result<Principal, api::Error> {
        if token == self.0.token {
            let c = self.0.config.lock().await;
            return Ok(Principal {
                id: c.id.clone(),
                name: c.name.clone(),
                owner: true,
            });
        }
        let mut state = self.0.state.lock().await;
        if let Some(session) = state.sessions.get_mut(&identity::token_hash(token)) {
            if now() < session.expires {
                session.last_seen = now();
                return Ok(Principal {
                    id: session.id.clone(),
                    name: session.name.clone(),
                    owner: false,
                });
            }
        }
        Err(api::Error::unauthorized())
    }
    async fn credential_matches_transport(&self, token: &str, secure: bool) -> bool {
        if token == self.0.token {
            return !secure;
        }
        self.0
            .state
            .lock()
            .await
            .sessions
            .get(&identity::token_hash(token))
            .is_none_or(|session| session.secure == secure)
    }
    async fn sweep(&self) {
        self.0.scan.sweep();
        let mut paths = Vec::new();
        let mut state = self.0.state.lock().await;
        let mut expired = false;
        for transfer in state.transfers.values_mut() {
            let live_browser = transfer
                .files
                .iter()
                .any(|f| f.storage == FileStorage::Browser)
                || transfer.view.recipient_id.starts_with("browser-");
            if live_browser
                && !transfer.view.terminal()
                && now().saturating_sub(transfer.view.created) > 300
            {
                transfer.view.status = "interrupted".into();
                transfer.view.error = Some("浏览器传输连续 5 分钟无进展，请重新发送或下载".into());
                expired = true;
            }
        }
        if expired {
            let _ = self.commit(&mut state).await;
            self.notify();
        }
        state.tickets.retain(|_, t| t.expires > now());
        state.sessions.retain(|_, s| now() < s.expires);
        state.peers.retain(|_, _| true);
        state
            .attempts
            .retain(|_, (start, _)| now().saturating_sub(*start) < 120);
        let stale: Vec<_> = state
            .drafts
            .iter()
            .filter(|(_, d)| {
                !d.files.iter().any(|file| file.uploading)
                    && now().saturating_sub(d.created) > if d.sent { RETENTION } else { 3600 }
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in stale {
            self.0
                .space_leases
                .lock()
                .unwrap()
                .remove(&format!("draft:{id}"));
            if let Some(d) = state.drafts.remove(&id) {
                state.reserved = state.reserved.saturating_sub(if d.sent {
                    0
                } else {
                    d.files
                        .iter()
                        .filter(|f| f.cached())
                        .map(|f| f.meta.size)
                        .sum()
                });
                if !d.sent {
                    paths.push(self.0.work.join(&id));
                }
            }
        }
        drop(state);
        for path in paths {
            let _ = tokio::fs::remove_dir_all(path).await;
        }
    }
}
fn platform() -> &'static str {
    if cfg!(target_os = "android") {
        "Android"
    } else if cfg!(target_os = "windows") {
        "Windows"
    } else {
        "Linux"
    }
}
fn default_config() -> Config {
    let id = uid();
    let name = names::for_id(&id);
    Config { id, name }
}
fn addresses(port: u16) -> Vec<String> {
    let mut candidates: Vec<_> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|interface| {
            let name = interface.name.to_ascii_lowercase();
            if ["rmnet", "ccmni", "pdp_ip"]
                .iter()
                .any(|prefix| name.starts_with(prefix))
            {
                return None;
            }
            let std::net::IpAddr::V4(ip) = interface.ip() else {
                return None;
            };
            if !(ip.is_private() || ip.is_link_local()) {
                return None;
            }
            let rank = if name.contains("wlan") || name.contains("wi-fi") || name.contains("wifi") {
                0
            } else if name.starts_with("eth") || name.starts_with("en") || name.contains("ethernet")
            {
                1
            } else {
                2
            };
            Some((rank, format!("http://{ip}:{port}")))
        })
        .collect();
    candidates.sort();
    let mut addresses: Vec<_> = candidates.into_iter().map(|(_, address)| address).collect();
    addresses.dedup();
    if addresses.is_empty() {
        addresses.push(format!("http://127.0.0.1:{port}"));
    }
    addresses
}
fn same_subnet(ip: std::net::Ipv4Addr) -> bool {
    if_addrs::get_if_addrs()
        .unwrap_or_default()
        .iter()
        .any(|interface| {
            if let if_addrs::IfAddr::V4(address) = &interface.addr {
                let mask = u32::from(address.netmask);
                (u32::from(address.ip) & mask) == (u32::from(ip) & mask)
            } else {
                false
            }
        })
}

fn clean_name(value: &str) -> anyhow::Result<String> {
    let value: String = value.trim().chars().filter(|c| !c.is_control()).collect();
    anyhow::ensure!(
        !value.is_empty() && value.chars().count() <= 64,
        "名称需为 1–64 个字符"
    );
    Ok(value)
}
fn safe_filename(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 240
        && value != "."
        && value != ".."
        && !value
            .chars()
            .any(|c| c.is_control() || matches!(c, '/' | '\\' | ':' | '\0'))
        && !Path::new(value).is_absolute()
}

fn capabilities() -> Vec<String> {
    vec![
        "groups-v1".into(),
        "signed-offers-v1".into(),
        "history-v1".into(),
        "dynamic-storage-v1".into(),
    ]
}

fn try_run_lock(file: &std::fs::File) -> std::io::Result<()> {
    #[cfg(target_os = "android")]
    return fs2::FileExt::try_lock_exclusive(file);
    #[cfg(not(target_os = "android"))]
    file.try_lock().map_err(Into::into)
}

fn capabilities_with_assistance(enabled: bool) -> Vec<String> {
    let mut values = capabilities();
    if enabled {
        values.push(assistance::CAPABILITY.into());
    }
    values
}

impl App {
    async fn inspect_peer(&self, address: &str, expected: Option<&Device>) -> api::Result<Device> {
        use futures_util::StreamExt;
        use serde_json::Value;
        let address = api::local_address(address)?;
        let response = self
            .0
            .client
            .get(format!("{address}/api/info"))
            .timeout(std::time::Duration::from_secs(5))
            .send()
            .await
            .map_err(|_| {
                api::Error::bad("HTTP 连接失败，请检查设备地址、网络和双方使用的连接协议")
            })?;
        if !response.status().is_success() {
            return Err(api::Error::bad("对方没有返回有效设备信息"));
        }
        let mut stream = response.bytes_stream();
        let mut bytes = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| api::Error::bad("读取设备信息失败"))?;
            if bytes.len() + chunk.len() > 64 * 1024 {
                return Err(api::Error::bad("设备信息过大"));
            }
            bytes.extend_from_slice(&chunk);
        }
        let info: Value =
            serde_json::from_slice(&bytes).map_err(|_| api::Error::bad("对方不是邻传设备"))?;
        if info["protocol"] != 1 {
            return Err(api::Error::bad("连接协议不兼容，请升级双方应用"));
        }
        let id = info["id"]
            .as_str()
            .filter(|id| uuid::Uuid::parse_str(id).is_ok())
            .ok_or_else(|| api::Error::bad("设备 ID 无效"))?
            .to_owned();
        let public_key = info["public_key"].as_str().unwrap_or("").to_owned();
        if let Some(expected) = expected {
            if id != expected.host_device_id
                || (!expected.public_key.is_empty() && public_key != expected.public_key)
            {
                return Err(api::Error::bad("设备身份发生变化，拒绝覆盖"));
            }
        }
        Ok(Device {
            id: id.clone(),
            name: info["name"]
                .as_str()
                .unwrap_or("邻传设备")
                .chars()
                .take(64)
                .collect(),
            platform: info["platform"]
                .as_str()
                .unwrap_or("设备")
                .chars()
                .take(20)
                .collect(),
            address,
            last_seen: now(),
            kind: "app".into(),
            host_device_id: id,
            public_key,
            capabilities: serde_json::from_value(info["capabilities"].clone()).unwrap_or_default(),
        })
    }
}

async fn sync_directory(path: PathBuf) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        tokio::task::spawn_blocking(move || std::fs::File::open(path)?.sync_all())
            .await
            .map_err(std::io::Error::other)??;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}
