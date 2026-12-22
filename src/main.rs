// ============================================================
// rdiskcached — Memcached 協定相容的磁碟快取伺服器
//
// 支援文字與二進位協定，相容 PHP memcache / memcached extension。
//
// 一致性模型：
//   同一個 key 的所有「磁碟 + 記憶體」異動都在同一把分段鎖內完成，
//   因此兩層不會互相矛盾，也不需要 CAS 重試迴圈。
// ============================================================

#![deny(clippy::unwrap_used)]
#![deny(clippy::expect_used)]

// ============================================================
// mod error
// ============================================================
mod error {
    use thiserror::Error;

    #[derive(Debug, Error)]
    pub enum CacheError {
        #[error("I/O error: {0}")]
        Io(#[from] std::io::Error),
        #[error("storage error: {0}")]
        Storage(#[from] fjall::Error),
        #[error("connection timed out")]
        Timeout,
        #[error("peer disconnected")]
        Disconnected,
        #[error("config error: {0}")]
        Config(String),
    }

    pub type Result<T> = std::result::Result<T, CacheError>;
}

// ============================================================
// mod config — TOML 設定檔
// ============================================================
mod config {
    use crate::error::{CacheError, Result};
    use serde::Deserialize;
    use std::net::IpAddr;
    use std::time::Duration;

    pub const DEFAULT_CONFIG_PATH: &str = "/etc/rdiskcached.conf";
    const MIB: usize = 1024 * 1024;
    /// 單筆資料上限的預設值與可設定的最大值（MB）
    const DEFAULT_ITEM_MB: usize = 2;
    const MAX_ITEM_MB: usize = 16;
    /// Memcached 協定規定的 key 長度上限
    pub const MAX_KEY_LEN: usize = 250;

    #[derive(Deserialize, Debug)]
    struct TomlFile {
        rdiskcached: TomlSection,
    }

    #[derive(Deserialize, Debug)]
    struct TomlSection {
        log_path:    Option<String>,
        db_path:     String,
        use_memory:  usize, // MB
        bind_ip:     String,
        listen_port: u16,
        threads:     usize, // 0 = 依 CPU 核心數
        debug:       Option<u8>,

        // 可選進階設定
        max_disk_mb:         Option<u64>, // 0 = 不限制
        max_item_mb:         Option<usize>, // 單筆資料上限
        sweep_interval_secs: Option<u64>, // 0 = 停用背景清理
        idle_ttl_secs:       Option<u64>,
        max_connections:     Option<usize>,
        read_timeout:        Option<u64>, // 0 = 不逾時
        metrics_ip:          Option<String>,
        metrics_port:        Option<u16>, // 0 = 停用
        log_json:            Option<bool>,
        daemonize:           Option<bool>,
    }

    #[derive(Debug, Clone)]
    pub struct ServerConfig {
        pub log_path:        Option<String>,
        pub db_path:         String,
        pub memory_mb:       usize,
        pub bind_ip:         IpAddr,
        pub port:            u16,
        pub threads:         usize,
        pub debug:           bool,
        pub max_disk_bytes:  u64,
        pub max_item_bytes:  usize,
        pub sweep_interval:  Option<Duration>,
        pub idle_ttl_secs:   u64,
        pub max_connections: usize,
        pub read_timeout:    Option<Duration>,
        pub metrics_ip:      IpAddr,
        pub metrics_port:    u16,
        pub log_json:        bool,
        pub daemonize:       bool,
    }

    fn parse_ip(name: &str, v: &str) -> Result<IpAddr> {
        v.trim()
            .parse()
            .map_err(|_| CacheError::Config(format!("{name}: invalid IP address {v:?}")))
    }

    fn secs(v: u64) -> Option<Duration> {
        (v > 0).then(|| Duration::from_secs(v))
    }

    impl ServerConfig {
        pub fn load(path: &str) -> Result<Self> {
            let raw = std::fs::read_to_string(path)
                .map_err(|e| CacheError::Config(format!("cannot read {path}: {e}")))?;
            Self::parse(&raw)
        }

        pub fn parse(raw: &str) -> Result<Self> {
            let file: TomlFile = toml::from_str(raw)
                .map_err(|e| CacheError::Config(format!("TOML parse error: {e}")))?;
            let s = file.rdiskcached;

            if s.use_memory == 0 {
                return Err(CacheError::Config("use_memory must be at least 1 (MB)".into()));
            }
            let max_connections = s.max_connections.unwrap_or(10_000);
            if max_connections == 0 || max_connections > 1_000_000 {
                return Err(CacheError::Config("max_connections must be 1..=1000000".into()));
            }
            let max_item_mb = s.max_item_mb.unwrap_or(DEFAULT_ITEM_MB);
            if !(1..=MAX_ITEM_MB).contains(&max_item_mb) {
                return Err(CacheError::Config(format!("max_item_mb must be 1..={MAX_ITEM_MB}")));
            }
            let bind_ip = parse_ip("bind_ip", &s.bind_ip)?;
            let metrics_ip = match s.metrics_ip {
                Some(ref v) => parse_ip("metrics_ip", v)?,
                None => bind_ip,
            };

            Ok(Self {
                log_path:        s.log_path,
                db_path:         s.db_path,
                memory_mb:       s.use_memory,
                bind_ip,
                port:            s.listen_port,
                threads:         if s.threads == 0 { num_cpus::get() } else { s.threads },
                debug:           s.debug.unwrap_or(0) != 0,
                max_disk_bytes:  s.max_disk_mb.unwrap_or(0).saturating_mul(1024 * 1024),
                max_item_bytes:  max_item_mb * MIB,
                sweep_interval:  secs(s.sweep_interval_secs.unwrap_or(60)),
                idle_ttl_secs:   s.idle_ttl_secs.unwrap_or(1800),
                max_connections,
                // 預設不逾時：PHP persistent connection 會長時間閒置，斷線偵測交給 TCP keepalive
                read_timeout:    secs(s.read_timeout.unwrap_or(0)),
                metrics_ip,
                metrics_port:    s.metrics_port.unwrap_or(9090),
                log_json:        s.log_json.unwrap_or(false),
                daemonize:       s.daemonize.unwrap_or(false),
            })
        }
    }
}

// ============================================================
// mod version — 日期版號：年.月日.當日序號，唯一來源為 Cargo.toml
// ============================================================
mod version {
    use std::sync::LazyLock;

    /// 正式版號，例如 26.1222.1
    pub const VERSION: &str = env!("CARGO_PKG_VERSION");

    /// 回給 client 的版號，例如 26.12.22.1。
    /// libmemcached（PHP memcached）要求每段數字不超過 255，否則 getVersion() 與
    /// getStats() 會失敗，因此將月日拆開
    pub fn wire_version() -> &'static str {
        static WIRE: LazyLock<String> = LazyLock::new(|| {
            let (yy, seq) = (env!("CARGO_PKG_VERSION_MAJOR"), env!("CARGO_PKG_VERSION_PATCH"));
            match env!("CARGO_PKG_VERSION_MINOR").parse::<u32>() {
                Ok(mmdd) => format!("{yy}.{}.{}.{seq}", mmdd / 100, mmdd % 100),
                Err(_) => VERSION.to_string(),
            }
        });
        &WIRE
    }
}

// ============================================================
// mod time
// ============================================================
mod time {
    use std::time::{SystemTime, UNIX_EPOCH};

    const THIRTY_DAYS: i64 = 2_592_000;

    pub fn now() -> u64 {
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
    }

    /// Memcached exptime → 絕對時間。0 = 永不過期，負數 = 立即過期（以 1 表示），
    /// 30 天以內為相對秒數，超過則視為 Unix timestamp。
    pub fn absolute_exptime(raw: i64) -> u64 {
        match raw {
            r if r < 0 => 1,
            0 => 0,
            r if r <= THIRTY_DAYS => now() + r as u64,
            r => r as u64,
        }
    }

    pub fn is_expired(exptime: u64) -> bool {
        exptime != 0 && exptime <= now()
    }
}

// ============================================================
// mod obs — 計數器與 Prometheus
//
// 熱路徑只更新 atomic；由背景工作每秒同步到 Prometheus。
// 指令標籤取自固定清單，client 無法製造新的時間序列。
// ============================================================
mod obs {
    use metrics::{counter, gauge, histogram, Histogram};
    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    use std::time::Instant;

    pub const COMMANDS: [&str; 20] = [
        "get", "set", "gets", "add", "replace", "append", "prepend", "cas", "incr", "decr",
        "delete", "touch", "gat", "gats", "stats", "flush_all", "version", "verbosity", "noop",
        "other",
    ];

    /// 資料過大的 log 每秒最多幾筆，避免異常的 client 寫滿磁碟
    pub const TOO_LARGE_LOGS_PER_SEC: u64 = 10;
    /// log 只記 key 的前幾個 bytes：PHP session 的 key 含有 session ID，不可完整寫入
    const LOG_KEY_PREFIX: usize = 8;

    pub struct Stats {
        pub started:           Instant,
        pub get_hits:          AtomicU64,
        pub get_misses:        AtomicU64,
        pub cmd_set:           AtomicU64,
        pub cmd_delete:        AtomicU64,
        pub cmd_touch:         AtomicU64,
        pub cmd_flush:         AtomicU64,
        pub errors:            AtomicU64,
        pub evictions:         AtomicU64,
        pub reclaimed:         AtomicU64,
        pub store_too_large:   AtomicU64,
        /// 這一秒內被拒絕的過大資料筆數，由 publish() 每秒歸零
        too_large_window:      AtomicU64,
        pub curr_connections:  AtomicU64,
        pub total_connections: AtomicU64,
        latency:               Vec<Histogram>,
    }

    pub fn inc(c: &AtomicU64) {
        c.fetch_add(1, Relaxed);
    }

    /// key 的開頭，特殊字元會跳脫（二進位協定的 key 可含換行，不跳脫可偽造 log）
    pub fn log_key(key: &[u8]) -> String {
        key[..key.len().min(LOG_KEY_PREFIX)].escape_ascii().to_string()
    }

    impl Stats {
        /// 需在 Prometheus recorder 安裝之後建立，histogram handle 才會生效
        pub fn new() -> Self {
            let z = || AtomicU64::new(0);
            Self {
                started: Instant::now(),
                get_hits: z(), get_misses: z(), cmd_set: z(), cmd_delete: z(), cmd_touch: z(),
                cmd_flush: z(), errors: z(), evictions: z(), reclaimed: z(),
                store_too_large: z(), too_large_window: z(),
                curr_connections: z(), total_connections: z(),
                latency: COMMANDS
                    .iter()
                    .map(|c| histogram!("rdiskcached_cmd_duration_seconds", "cmd" => *c))
                    .collect(),
            }
        }

        pub fn observe(&self, cmd: &str, start: Instant) {
            let i = COMMANDS.iter().position(|c| *c == cmd).unwrap_or(COMMANDS.len() - 1);
            self.latency[i].record(start.elapsed().as_secs_f64());
        }

        /// 資料過大被拒絕：每次都計數，log 則限制每秒筆數
        pub fn too_large(&self, cmd: &str, key: &[u8], size: usize, limit: usize) {
            inc(&self.store_too_large);
            if self.too_large_window.fetch_add(1, Relaxed) < TOO_LARGE_LOGS_PER_SEC {
                tracing::warn!(cmd, key_prefix = %log_key(key), key_len = key.len(), size, limit,
                               "object too large, rejected");
            }
        }

        /// 每秒呼叫一次
        pub fn publish(&self, items: u64, bytes: u64, disk_bytes: u64) {
            counter!("rdiskcached_get_hits_total").absolute(self.get_hits.load(Relaxed));
            counter!("rdiskcached_get_misses_total").absolute(self.get_misses.load(Relaxed));
            counter!("rdiskcached_cmd_set_total").absolute(self.cmd_set.load(Relaxed));
            counter!("rdiskcached_cmd_delete_total").absolute(self.cmd_delete.load(Relaxed));
            counter!("rdiskcached_errors_total").absolute(self.errors.load(Relaxed));
            counter!("rdiskcached_evictions_total").absolute(self.evictions.load(Relaxed));
            let skipped = self.too_large_window.swap(0, Relaxed).saturating_sub(TOO_LARGE_LOGS_PER_SEC);
            if skipped > 0 {
                tracing::warn!(skipped, "more oversized objects rejected, log entries suppressed");
            }
            counter!("rdiskcached_store_too_large_total").absolute(self.store_too_large.load(Relaxed));
            counter!("rdiskcached_reclaimed_total").absolute(self.reclaimed.load(Relaxed));
            gauge!("rdiskcached_active_connections").set(self.curr_connections.load(Relaxed) as f64);
            gauge!("rdiskcached_db_items").set(items as f64);
            gauge!("rdiskcached_db_bytes").set(bytes as f64);
            gauge!("rdiskcached_disk_bytes").set(disk_bytes as f64);
        }
    }

    pub fn start_prometheus_exporter(addr: SocketAddr) {
        if addr.port() == 0 {
            return;
        }
        let buckets = [
            0.000_01, 0.000_05, 0.000_1, 0.000_25, 0.000_5, 0.001, 0.005, 0.025, 0.1, 0.5, 2.0,
        ];
        let res = metrics_exporter_prometheus::PrometheusBuilder::new()
            .with_http_listener(addr)
            .set_buckets(&buckets)
            .and_then(|b| b.install());
        match res {
            Ok(()) => tracing::info!(%addr, "Prometheus metrics endpoint ready"),
            // 非核心功能，失敗不影響快取服務
            Err(e) => tracing::warn!(%addr, error = %e, "Prometheus exporter failed to start"),
        }
    }
}

// ============================================================
// mod store — fjall（磁碟，LSM-tree）+ Moka（記憶體）
//
// 所有方法都是同步的，可能阻塞於磁碟；呼叫端須以 blocking() 包起來
// （cached() 除外，它只碰記憶體）。
// ============================================================
mod store {
    use crate::error::Result;
    use crate::obs::{inc, Stats};
    use crate::time::is_expired;
    use bytes::Bytes;
    use fjall::{Database, Keyspace, KeyspaceCreateOptions, PersistMode};
    use moka::sync::Cache;
    use std::collections::hash_map::RandomState;
    use std::hash::BuildHasher;
    use std::ops::Bound;
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    use std::sync::{Arc, Mutex, MutexGuard};
    use std::time::Duration;

    const STRIPES: usize = 1024;
    /// 每筆 Moka 項目除 key/value 以外的估計額外開銷（bytes）
    const MEM_OVERHEAD: usize = 200;
    const EVICT_SAMPLE: usize = 64;

    /// cas 編號一次保留一段，重啟後從下一段開始，因此不會重複
    const CAS_BLOCK: u64 = 1 << 20;
    const MIB: u64 = 1024 * 1024;

    const META_CAS: &str = "cas_reserved";
    const META_CUTOFF: &str = "flush_cutoff";
    const META_COUNTERS: &str = "clean_counters";

    // ── 磁碟紀錄格式 ────────────────────────────────────────
    // [0..4] flags  [4..12] exptime  [12..20] cas  [20..] data（皆為 big-endian）
    const HEADER: usize = 20;

    #[derive(Clone, Debug)]
    pub struct Item(Bytes);

    impl Item {
        fn build(flags: u32, exptime: u64, cas: u64, data: &[&[u8]]) -> Self {
            let len: usize = data.iter().map(|d| d.len()).sum();
            let mut v = Vec::with_capacity(HEADER + len);
            v.extend_from_slice(&flags.to_be_bytes());
            v.extend_from_slice(&exptime.to_be_bytes());
            v.extend_from_slice(&cas.to_be_bytes());
            for d in data {
                v.extend_from_slice(d);
            }
            Self(Bytes::from(v))
        }
        fn from_disk(raw: &[u8]) -> Option<Self> {
            // 複製一份，避免快取中的小物件拖住整個磁碟區塊
            (raw.len() >= HEADER).then(|| Self(Bytes::copy_from_slice(raw)))
        }
        fn u64_at(&self, at: usize) -> u64 {
            let mut b = [0u8; 8];
            b.copy_from_slice(&self.0[at..at + 8]);
            u64::from_be_bytes(b)
        }
        pub fn flags(&self) -> u32 {
            u32::from_be_bytes([self.0[0], self.0[1], self.0[2], self.0[3]])
        }
        pub fn exptime(&self) -> u64 { self.u64_at(4) }
        pub fn cas(&self) -> u64 { self.u64_at(12) }
        pub fn data(&self) -> &[u8] { &self.0[HEADER..] }
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    pub enum Mode { Set, Add, Replace, Append, Prepend }

    #[derive(Debug, PartialEq)]
    #[allow(clippy::enum_variant_names)]
    pub enum Stored { Ok(u64), NotStored, Exists, NotFound, TooLarge(usize) }

    #[derive(Debug, PartialEq)]
    pub enum Arith { Ok { value: u64, cas: u64 }, NotFound, NonNumeric, Exists }

    #[derive(Debug, PartialEq)]
    pub enum Deleted { Ok, NotFound, Exists }

    pub struct Store {
        db:           Database,
        data:         Keyspace,
        meta:         Keyspace,
        cache:        Cache<Box<[u8]>, Item>,
        stripes:      Vec<Mutex<()>>,
        hasher:       RandomState,
        /// flush_all 的界線：cas 小於等於此值的項目一律視為不存在
        cutoff:       AtomicU64,
        items:        AtomicU64,
        bytes:        AtomicU64,
        max_bytes:    u64,
        max_item:     usize,
        evict_cursor: Mutex<Option<Bytes>>,
        /// (下一個 cas, 已保留的上限)
        cas_seq:      Mutex<(u64, u64)>,
        pub stats:    Arc<Stats>,
    }

    fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
        m.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn sub(c: &AtomicU64, n: u64) {
        // 不用 fetch_update：新版 Rust 已將它改名為 try_update，舊版則沒有新名稱
        let mut cur = c.load(Relaxed);
        while let Err(now) = c.compare_exchange_weak(cur, cur.saturating_sub(n), Relaxed, Relaxed) {
            cur = now;
        }
    }

    fn read_u64(b: &[u8]) -> Option<u64> {
        Some(u64::from_be_bytes(b.get(..8)?.try_into().ok()?))
    }

    impl Store {
        pub fn open(
            path: &str,
            memory_bytes: u64,
            idle_ttl_secs: u64,
            max_bytes: u64,
            max_item: usize,
            stats: Arc<Stats>,
        ) -> Result<Self> {
            // 記憶體預算：3/4 給 Moka，1/8 給磁碟區塊快取，1/8 給寫入緩衝
            let block_cache = memory_bytes / 8;
            let memtable = (memory_bytes / 8).clamp(4 * MIB, 64 * MIB);
            let db = Database::builder(path)
                .cache_size(block_cache)
                .max_journaling_size(128 * MIB)
                .open()?;
            let data = db.keyspace("data", || {
                KeyspaceCreateOptions::default().max_memtable_size(memtable)
            })?;
            let meta = db.keyspace("meta", KeyspaceCreateOptions::default)?;
            let get_meta = |k: &str| -> Result<Option<u64>> {
                Ok(meta.get(k)?.and_then(|v| read_u64(&v)))
            };
            let cutoff = get_meta(META_CUTOFF)?.unwrap_or(0);
            let cas_start = get_meta(META_CAS)?.unwrap_or(1);

            let mut b = Cache::builder()
                .max_capacity(memory_bytes / 4 * 3)
                .weigher(#[allow(clippy::borrowed_box)] |k: &Box<[u8]>, v: &Item| {
                    (k.len() + v.0.len() + MEM_OVERHEAD).try_into().unwrap_or(u32::MAX)
                });
            if idle_ttl_secs > 0 {
                b = b.time_to_idle(Duration::from_secs(idle_ttl_secs));
            }

            // 正常關機時會存下計數；非正常關機則重新掃描
            let saved = meta.get(META_COUNTERS)?;
            if saved.is_some() {
                meta.remove(META_COUNTERS)?;
                db.persist(PersistMode::SyncAll)?;
            }
            let counters = saved.and_then(|v| Some((read_u64(&v)?, read_u64(v.get(8..)?)?)));
            let (items, bytes) = match counters {
                Some(c) => c,
                None => {
                    let t = std::time::Instant::now();
                    let (mut n, mut size) = (0u64, 0u64);
                    for kv in data.iter() {
                        let (k, v) = kv.into_inner()?;
                        size += (k.len() + v.len()) as u64;
                        if v.get(12..).and_then(read_u64).is_some_and(|cas| cas > cutoff) {
                            n += 1;
                        }
                    }
                    if n > 0 {
                        tracing::info!(items = n, elapsed = ?t.elapsed(), "rebuilt counters by full scan");
                    }
                    (n, size)
                }
            };

            Ok(Self {
                db, data, meta,
                cache: b.build(),
                stripes: (0..STRIPES).map(|_| Mutex::new(())).collect(),
                hasher: RandomState::new(),
                cutoff: AtomicU64::new(cutoff),
                items: AtomicU64::new(items),
                bytes: AtomicU64::new(bytes),
                max_bytes,
                max_item,
                evict_cursor: Mutex::new(None),
                cas_seq: Mutex::new((cas_start, cas_start)),
                stats,
            })
        }

        pub fn items(&self) -> u64 { self.items.load(Relaxed) }
        pub fn bytes(&self) -> u64 { self.bytes.load(Relaxed) }
        pub fn max_bytes(&self) -> u64 { self.max_bytes }
        /// 單筆資料上限（bytes）
        pub fn max_item(&self) -> usize { self.max_item }

        fn guard(&self, key: &[u8]) -> MutexGuard<'_, ()> {
            lock(&self.stripes[self.hasher.hash_one(key) as usize % STRIPES])
        }

        fn live(&self, it: &Item) -> bool {
            it.cas() > self.cutoff.load(Relaxed) && !is_expired(it.exptime())
        }

        /// 單調遞增且重啟後不重複
        fn next_cas(&self) -> Result<u64> {
            let mut g = lock(&self.cas_seq);
            if g.0 >= g.1 {
                let upto = g.0 + CAS_BLOCK;
                self.meta.insert(META_CAS, upto.to_be_bytes())?;
                self.db.persist(PersistMode::SyncAll)?;
                g.1 = upto;
            }
            g.0 += 1;
            Ok(g.0 - 1)
        }

        // ── 以下 *_locked 方法必須在持有該 key 的分段鎖時呼叫 ──

        fn current_locked(&self, key: &[u8]) -> Result<Option<Item>> {
            let it = match self.cache.get(key) {
                Some(it) => Some(it),
                None => self.data.get(key)?.and_then(|v| Item::from_disk(&v)),
            };
            Ok(it.filter(|i| self.live(i)))
        }

        fn account(&self, key: &[u8], old: Option<&[u8]>, new: Option<&Item>) {
            if let Some(n) = new {
                self.items.fetch_add(1, Relaxed);
                self.bytes.fetch_add((key.len() + n.0.len()) as u64, Relaxed);
            }
            if let Some(o) = old {
                sub(&self.bytes, (key.len() + o.len()) as u64);
                // flush_all 時已將 items 歸零，界線之前的項目不可再扣一次
                let cutoff = self.cutoff.load(Relaxed);
                if o.get(12..).and_then(read_u64).is_some_and(|cas| cas > cutoff) {
                    sub(&self.items, 1);
                }
            }
        }

        /// 磁碟上的原始紀錄（含已過期者）；記憶體中若有就不必讀碟
        fn raw_locked(&self, key: &[u8]) -> Result<Option<Bytes>> {
            Ok(match self.cache.get(key) {
                Some(it) => Some(it.0),
                None => self.data.get(key)?.map(|v| Bytes::copy_from_slice(&v)),
            })
        }

        fn put_locked(&self, key: &[u8], it: Item) -> Result<()> {
            let old = self.raw_locked(key)?;
            self.data.insert(key, it.0.as_ref())?;
            self.account(key, old.as_deref(), Some(&it));
            self.cache.insert(key.into(), it);
            Ok(())
        }

        fn remove_locked(&self, key: &[u8]) -> Result<bool> {
            let old = self.raw_locked(key)?;
            if old.is_some() {
                self.data.remove(key)?;
            }
            self.account(key, old.as_deref(), None);
            self.cache.invalidate(key);
            Ok(old.is_some())
        }

        // ── 讀取 ────────────────────────────────────────────

        /// 只查記憶體。None = 不在記憶體，需再呼叫 load()
        pub fn cached(&self, key: &[u8]) -> Option<Option<Item>> {
            self.cache.get(key).map(|it| self.live(&it).then_some(it))
        }

        pub fn in_memory(&self, key: &[u8]) -> bool {
            self.cache.contains_key(key)
        }

        pub fn load(&self, key: &[u8]) -> Result<Option<Item>> {
            let _g = self.guard(key);
            let it = self.current_locked(key)?;
            if let Some(ref i) = it {
                self.cache.insert(key.into(), i.clone());
            }
            Ok(it)
        }

        // ── 寫入 ────────────────────────────────────────────

        /// `expect_cas` 非 0 時，只有目前 cas 相符才寫入
        pub fn store(
            &self, mode: Mode, key: &[u8], flags: u32, exptime: u64, data: &[u8], expect_cas: u64,
        ) -> Result<Stored> {
            let res = {
                let _g = self.guard(key);
                let needs_current = mode != Mode::Set || expect_cas != 0;
                let cur = if needs_current { self.current_locked(key)? } else { None };

                if expect_cas != 0 {
                    match cur {
                        None => return Ok(Stored::NotFound),
                        Some(ref c) if c.cas() != expect_cas => return Ok(Stored::Exists),
                        _ => {}
                    }
                }
                let cas = self.next_cas()?;
                let it = match (mode, &cur) {
                    (Mode::Set, _) | (Mode::Add, None) | (Mode::Replace, Some(_)) => {
                        Item::build(flags, exptime, cas, &[data])
                    }
                    (Mode::Append | Mode::Prepend, Some(c)) => {
                        let size = c.data().len() + data.len();
                        if size > self.max_item {
                            return Ok(Stored::TooLarge(size));
                        }
                        let parts = if mode == Mode::Append { [c.data(), data] } else { [data, c.data()] };
                        Item::build(c.flags(), c.exptime(), cas, &parts)
                    }
                    _ => return Ok(Stored::NotStored),
                };
                if is_expired(it.exptime()) {
                    self.remove_locked(key)?; // 已過期的寫入等同刪除，不必落盤
                } else {
                    self.put_locked(key, it)?;
                }
                Stored::Ok(cas)
            };
            self.enforce_limit()?; // 須在釋放分段鎖之後
            Ok(res)
        }

        /// `create` = Some((初始值, exptime)) 時，key 不存在則建立（二進位協定）
        pub fn arith(
            &self, key: &[u8], incr: bool, delta: u64, create: Option<(u64, u64)>, expect_cas: u64,
        ) -> Result<Arith> {
            let _g = self.guard(key);
            let Some(c) = self.current_locked(key)? else {
                let Some((value, exptime)) = create else { return Ok(Arith::NotFound) };
                let cas = self.next_cas()?;
                self.put_locked(key, Item::build(0, exptime, cas, &[value.to_string().as_bytes()]))?;
                return Ok(Arith::Ok { value, cas });
            };
            if expect_cas != 0 && c.cas() != expect_cas {
                return Ok(Arith::Exists);
            }
            let Some(cur) = std::str::from_utf8(c.data()).ok()
                .and_then(|s| s.trim_end().parse::<u64>().ok())
            else {
                return Ok(Arith::NonNumeric);
            };
            // 與 memcached 一致：incr 溢位時繞回，decr 最低為 0
            let value = if incr { cur.wrapping_add(delta) } else { cur.saturating_sub(delta) };
            let cas = self.next_cas()?;
            self.put_locked(key, Item::build(c.flags(), c.exptime(), cas, &[value.to_string().as_bytes()]))?;
            Ok(Arith::Ok { value, cas })
        }

        pub fn touch(&self, key: &[u8], exptime: u64) -> Result<Option<Item>> {
            let _g = self.guard(key);
            let Some(c) = self.current_locked(key)? else { return Ok(None) };
            let it = Item::build(c.flags(), exptime, c.cas(), &[c.data()]);
            if is_expired(exptime) {
                self.remove_locked(key)?;
            } else {
                self.put_locked(key, it.clone())?;
            }
            Ok(Some(it))
        }

        pub fn delete(&self, key: &[u8], expect_cas: u64) -> Result<Deleted> {
            let _g = self.guard(key);
            let cur = self.current_locked(key)?;
            if let Some(ref c) = cur {
                if expect_cas != 0 && c.cas() != expect_cas {
                    return Ok(Deleted::Exists);
                }
            }
            self.remove_locked(key)?;
            Ok(if cur.is_some() { Deleted::Ok } else { Deleted::NotFound })
        }

        /// O(1)：只移動界線，實際空間由背景清理回收
        pub fn flush_all(&self) -> Result<()> {
            {
                let _all: Vec<_> = self.stripes.iter().map(lock).collect();
                let cutoff = self.next_cas()?;
                self.meta.insert(META_CUTOFF, cutoff.to_be_bytes())?;
                self.cutoff.store(cutoff, Relaxed);
                self.items.store(0, Relaxed);
                self.cache.invalidate_all();
            }
            self.sync()
        }

        // ── 空間回收 ────────────────────────────────────────

        fn scan(&self, after: Option<&Bytes>, n: usize) -> Result<Vec<(Bytes, Bytes)>> {
            let from = after.map_or(Bound::Unbounded, |k| Bound::Excluded(k.clone()));
            self.data
                .range::<Bytes, _>((from, Bound::Unbounded))
                .take(n)
                .map(|kv| {
                    let (k, v) = kv.into_inner()?;
                    Ok((Bytes::copy_from_slice(&k), Bytes::copy_from_slice(&v)))
                })
                .collect()
        }

        fn is_dead(&self, raw: &[u8]) -> bool {
            Item::from_disk(raw).is_none_or(|i| !self.live(&i))
        }

        /// 在鎖內重新確認後才刪除，不會誤刪剛寫入的新值
        fn remove_if(&self, key: &[u8], cond: impl Fn(&[u8]) -> bool) -> Result<bool> {
            let _g = self.guard(key);
            match self.raw_locked(key)? {
                Some(v) if cond(&v) => self.remove_locked(key),
                _ => Ok(false),
            }
        }

        /// 清理一批過期或已 flush 的項目。回傳 (掃描數, 刪除數)；掃描數為 0 表示一輪結束
        pub fn sweep(&self, cursor: &mut Option<Bytes>, n: usize) -> Result<(usize, usize)> {
            let batch = self.scan(cursor.as_ref(), n)?;
            let mut removed = 0;
            for (k, v) in &batch {
                if self.is_dead(v) && self.remove_if(k, |cur| self.is_dead(cur))? {
                    removed += 1;
                    inc(&self.stats.reclaimed);
                }
            }
            *cursor = batch.last().map(|(k, _)| k.clone());
            Ok((batch.len(), removed))
        }

        /// 超過容量上限時淘汰：輪流取樣一批，先清已失效的，
        /// 再淘汰其中最舊的一半（不在記憶體中的冷資料優先）
        fn enforce_limit(&self) -> Result<()> {
            if self.max_bytes == 0 || self.bytes() <= self.max_bytes {
                return Ok(());
            }
            // 已有其他連線在淘汰就不重複做；嚴重超量時則排隊等待，形成背壓
            let mut cursor = match self.evict_cursor.try_lock() {
                Ok(c) => c,
                Err(_) if self.bytes() < self.max_bytes + self.max_bytes / 20 => return Ok(()),
                Err(_) => lock(&self.evict_cursor),
            };
            for _ in 0..8 {
                if self.bytes() <= self.max_bytes {
                    break;
                }
                let mut batch = self.scan(cursor.as_ref(), EVICT_SAMPLE)?;
                *cursor = batch.last().map(|(k, _)| k.clone());
                batch.sort_by_cached_key(|(k, v)| {
                    let dead = self.is_dead(v);
                    (!dead, self.cache.contains_key(k.as_ref()), v.get(12..).and_then(read_u64))
                });
                let quota = batch.len().div_ceil(2);
                for (i, (k, v)) in batch.iter().enumerate() {
                    let dead = self.is_dead(v);
                    if !dead && (i >= quota || self.bytes() <= self.max_bytes) {
                        break;
                    }
                    if self.remove_if(k, |cur| cur == v.as_ref())? {
                        inc(if dead { &self.stats.reclaimed } else { &self.stats.evictions });
                    }
                }
            }
            Ok(())
        }

        #[cfg(test)]
        pub fn drop_from_memory(&self, key: &[u8]) {
            self.cache.invalidate(key);
        }

        /// 將日誌 fsync 到磁碟
        pub fn sync(&self) -> Result<()> {
            Ok(self.db.persist(PersistMode::SyncAll)?)
        }

        /// 實際佔用的磁碟空間（含日誌與尚未 compaction 的部分）
        pub fn disk_usage(&self) -> u64 {
            self.db.disk_space().unwrap_or(0)
        }

        /// 正常關機：保存計數並確保落盤
        pub fn close(&self) -> Result<()> {
            let mut c = [0u8; 16];
            c[..8].copy_from_slice(&self.items().to_be_bytes());
            c[8..].copy_from_slice(&self.bytes().to_be_bytes());
            self.meta.insert(META_COUNTERS, c)?;
            self.sync()
        }
    }
}

// ============================================================
// mod protocol — 連線處理與兩種協定共用的部分
// ============================================================
mod protocol {
    use crate::error::{CacheError, Result};
    use crate::obs::inc;
    use crate::store::{Item, Store};
    use bytes::{Buf, BytesMut};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    use tokio::sync::watch;

    const OUT_FLUSH: usize = 64 * 1024;
    const READ_CHUNK: usize = 16 * 1024;
    /// 每次最多預先配置的讀取空間：只憑 client 宣告的長度，不該占用大量記憶體
    const MAX_RESERVE: usize = 2 * 1024 * 1024;
    /// 請求超過此大小時，處理完就釋放緩衝區，避免閒置的持久連線占住記憶體
    const RELEASE_OVER: usize = 256 * 1024;
    /// 寫入超過此大小時，不在 async 執行緒上直接執行
    const BLOCKING_OVER: usize = 256 * 1024;
    const WRITE_TIMEOUT: Duration = Duration::from_secs(60);

    /// 處理一個請求後的結果
    pub(crate) enum Step {
        /// 緩衝區至少要有這麼多 bytes 才能繼續
        Need(usize),
        /// 已處理 n bytes；n 可大於緩衝區長度，其餘會在收到時直接丟棄
        Done(usize),
        /// 送出目前的回應後關閉連線
        Close,
    }

    pub struct Conn {
        sock:                TcpStream,
        pub(crate) out:      Vec<u8>,
        pub(crate) store:    Arc<Store>,
        pub(crate) threads:  usize,
        read_timeout:        Option<Duration>,
        shutdown:            watch::Receiver<bool>,
    }

    /// 會等待磁碟的操作：通知 Tokio 先把其他連線移到別的執行緒
    pub(crate) fn blocking<R>(f: impl FnOnce() -> R) -> R {
        tokio::task::block_in_place(f)
    }

    impl Conn {
        pub fn new(
            sock: TcpStream, store: Arc<Store>, threads: usize,
            read_timeout: Option<Duration>, shutdown: watch::Receiver<bool>,
        ) -> Self {
            Self { sock, out: Vec::with_capacity(4096), store, threads, read_timeout, shutdown }
        }

        pub async fn run(&mut self) -> Result<()> {
            let mut buf = BytesMut::with_capacity(READ_CHUNK);
            let mut need = 1usize;
            let mut skip = 0usize;

            loop {
                if skip > 0 {
                    let n = skip.min(buf.len());
                    buf.advance(n);
                    skip -= n;
                }
                while skip == 0 && buf.len() >= need {
                    let step = if buf[0] == crate::binary::MAGIC_REQ {
                        self.binary(&buf).await?
                    } else {
                        self.text(&buf).await?
                    };
                    match step {
                        Step::Need(n) => need = n.max(buf.len() + 1),
                        Step::Done(n) => {
                            need = 1;
                            skip = n.saturating_sub(buf.len());
                            buf.advance(n.min(buf.len()));
                            if n > RELEASE_OVER && buf.len() <= READ_CHUNK {
                                let rest = std::mem::replace(&mut buf, BytesMut::with_capacity(READ_CHUNK));
                                buf.extend_from_slice(&rest);
                            }
                            self.flush_if_large().await?;
                        }
                        Step::Close => return self.flush().await,
                    }
                }
                self.flush().await?;

                buf.reserve(need.saturating_sub(buf.len()).clamp(READ_CHUNK, MAX_RESERVE));
                let n = tokio::select! {
                    r = read_some(&mut self.sock, &mut buf, self.read_timeout) => r?,
                    _ = self.shutdown.wait_for(|s| *s) => return Ok(()),
                };
                if n == 0 {
                    return Err(CacheError::Disconnected);
                }
            }
        }

        pub(crate) async fn flush(&mut self) -> Result<()> {
            if !self.out.is_empty() {
                tokio::time::timeout(WRITE_TIMEOUT, self.sock.write_all(&self.out))
                    .await
                    .map_err(|_| CacheError::Timeout)??;
                self.out.clear();
                self.out.shrink_to(OUT_FLUSH);
            }
            Ok(())
        }

        pub(crate) async fn flush_if_large(&mut self) -> Result<()> {
            if self.out.len() >= OUT_FLUSH { self.flush().await } else { Ok(()) }
        }

        pub(crate) fn lookup(&self, key: &[u8]) -> Result<Option<Item>> {
            let it = match self.store.cached(key) {
                Some(hit) => hit,
                None => blocking(|| self.store.load(key))?,
            };
            self.count_get(it.is_some());
            Ok(it)
        }

        /// 異動單一 key。key 在記憶體中時不需讀碟，直接執行（切換執行緒反而拉高尾延遲）；
        /// 否則要先從磁碟查舊值，以 blocking() 執行避免拖住其他連線
        pub(crate) fn mutate<R>(&self, key: &[u8], f: impl FnOnce(&Store) -> R) -> R {
            if self.store.in_memory(key) { f(&self.store) } else { blocking(|| f(&self.store)) }
        }

        /// 寫入資料。大型資料光是寫日誌就要數十毫秒，一律以 blocking() 執行
        pub(crate) fn mutate_with<R>(&self, key: &[u8], data: &[u8], f: impl FnOnce(&Store) -> R) -> R {
            if data.len() > BLOCKING_OVER { blocking(|| f(&self.store)) } else { self.mutate(key, f) }
        }

        pub(crate) fn count_get(&self, hit: bool) {
            let s = &self.store.stats;
            inc(if hit { &s.get_hits } else { &s.get_misses });
        }

        pub(crate) fn too_large(&self, cmd: &str, key: &[u8], size: usize) {
            self.store.stats.too_large(cmd, key, size, self.store.max_item());
        }

        pub(crate) fn storage_error(&self, cmd: &str, e: &CacheError) {
            inc(&self.store.stats.errors);
            tracing::error!(cmd, error = %e, "storage operation failed");
        }

        /// flush_all；delay 為 Memcached exptime 格式，0 = 立即
        pub(crate) fn flush_all(&self, delay: i64) -> Result<()> {
            inc(&self.store.stats.cmd_flush);
            let at = crate::time::absolute_exptime(delay);
            let wait = at.saturating_sub(crate::time::now());
            if wait == 0 {
                return blocking(|| self.store.flush_all());
            }
            let store = self.store.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(wait)).await;
                if let Err(e) = blocking(|| store.flush_all()) {
                    tracing::error!(error = %e, "delayed flush_all failed");
                }
            });
            Ok(())
        }

        pub(crate) fn stat_lines(&self) -> Vec<(&'static str, String)> {
            use std::sync::atomic::Ordering::Relaxed;
            let (st, s) = (&self.store, &self.store.stats);
            let (hits, misses) = (s.get_hits.load(Relaxed), s.get_misses.load(Relaxed));
            vec![
                ("pid", std::process::id().to_string()),
                ("uptime", s.started.elapsed().as_secs().to_string()),
                ("time", crate::time::now().to_string()),
                ("version", crate::version::wire_version().to_string()),
                ("rdiskcached_version", crate::version::VERSION.to_string()),
                ("pointer_size", usize::BITS.to_string()),
                ("curr_connections", s.curr_connections.load(Relaxed).to_string()),
                ("total_connections", s.total_connections.load(Relaxed).to_string()),
                ("cmd_get", (hits + misses).to_string()),
                ("cmd_set", s.cmd_set.load(Relaxed).to_string()),
                ("cmd_flush", s.cmd_flush.load(Relaxed).to_string()),
                ("cmd_touch", s.cmd_touch.load(Relaxed).to_string()),
                ("get_hits", hits.to_string()),
                ("get_misses", misses.to_string()),
                ("curr_items", st.items().to_string()),
                ("total_items", s.cmd_set.load(Relaxed).to_string()),
                ("bytes", st.bytes().to_string()),
                ("disk_bytes", st.disk_usage().to_string()),
                ("limit_maxbytes", st.max_bytes().to_string()),
                ("evictions", s.evictions.load(Relaxed).to_string()),
                ("reclaimed", s.reclaimed.load(Relaxed).to_string()),
                ("store_too_large", s.store_too_large.load(Relaxed).to_string()),
                ("threads", self.threads.to_string()),
            ]
        }
    }

    async fn read_some(sock: &mut TcpStream, buf: &mut BytesMut, t: Option<Duration>) -> Result<usize> {
        match t {
            None => Ok(sock.read_buf(buf).await?),
            Some(t) => Ok(tokio::time::timeout(t, sock.read_buf(buf))
                .await
                .map_err(|_| CacheError::Timeout)??),
        }
    }
}

// ============================================================
// mod text — Memcached 文字協定
// ============================================================
mod text {
    use crate::config::MAX_KEY_LEN;
    use crate::error::Result;
    use crate::obs::inc;
    use crate::protocol::{Conn, Step};
    use crate::store::{Arith, Deleted, Item, Mode, Stored};
    use crate::time::absolute_exptime;
    use std::io::Write;
    use std::time::Instant;

    /// 一般指令行上限；get 類可帶大量 key，另給較大的上限
    const MAX_LINE: usize = 2048;
    const MAX_GET_LINE: usize = 4 * 1024 * 1024;
    const MAX_TOKENS: usize = 8;

    const BAD_FORMAT: &[u8] = b"CLIENT_ERROR bad command line format\r\n";
    const TOO_LARGE: &[u8] = b"SERVER_ERROR object too large for cache\r\n";
    const STORAGE_FAIL: &[u8] = b"SERVER_ERROR storage failure\r\n";

    pub fn parse_num<T: std::str::FromStr>(b: &[u8]) -> Option<T> {
        std::str::from_utf8(b).ok()?.parse().ok()
    }

    fn valid_key(k: &[u8]) -> bool {
        !k.is_empty() && k.len() <= MAX_KEY_LEN && !k.iter().any(|b| b.is_ascii_control())
    }

    fn tokens(line: &[u8]) -> impl Iterator<Item = &[u8]> + Clone {
        line.split(|b| *b == b' ').filter(|t| !t.is_empty())
    }

    fn command_name(tok: &[u8]) -> &'static str {
        crate::obs::COMMANDS
            .iter()
            .find(|c| c.as_bytes().eq_ignore_ascii_case(tok))
            .copied()
            .unwrap_or("other")
    }

    fn write_value(out: &mut Vec<u8>, key: &[u8], it: &Item, with_cas: bool) {
        out.extend_from_slice(b"VALUE ");
        out.extend_from_slice(key);
        // 寫入 Vec 不會失敗
        let _ = write!(out, " {} {}", it.flags(), it.data().len());
        if with_cas {
            let _ = write!(out, " {}", it.cas());
        }
        out.extend_from_slice(b"\r\n");
        out.extend_from_slice(it.data());
        out.extend_from_slice(b"\r\n");
    }

    impl Conn {
        pub(crate) async fn text(&mut self, buf: &[u8]) -> Result<Step> {
            let Some(lf) = memchr::memchr(b'\n', buf) else {
                let is_get = buf.len() >= 3
                    && (buf[..3].eq_ignore_ascii_case(b"get") || buf[..3].eq_ignore_ascii_case(b"gat"));
                if buf.len() > if is_get { MAX_GET_LINE } else { MAX_LINE } {
                    self.out.extend_from_slice(b"CLIENT_ERROR line too long\r\n");
                    return Ok(Step::Close);
                }
                // 長度倍增再重掃，避免超長 get 造成 O(n²)
                return Ok(Step::Need(if buf.len() > 65_536 { buf.len() + buf.len() / 4 } else { 0 }));
            };
            let used = lf + 1;
            let line = buf[..lf].strip_suffix(b"\r").unwrap_or(&buf[..lf]);
            let mut it = tokens(line);
            let Some(first) = it.next() else {
                self.out.extend_from_slice(b"ERROR\r\n");
                return Ok(Step::Done(used));
            };
            let cmd = command_name(first);
            let start = Instant::now();

            let step = match cmd {
                "get" | "gets" => {
                    self.text_get(it, None, cmd == "gets").await?;
                    Step::Done(used)
                }
                "gat" | "gats" => {
                    match it.next().and_then(parse_num::<i64>) {
                        Some(e) => self.text_get(it, Some(absolute_exptime(e)), cmd == "gats").await?,
                        None => self.out.extend_from_slice(b"CLIENT_ERROR invalid exptime argument\r\n"),
                    }
                    Step::Done(used)
                }
                _ => {
                    let mut t = [&b""[..]; MAX_TOKENS];
                    let mut n = 0;
                    for tok in tokens(line) {
                        if n < MAX_TOKENS {
                            t[n] = tok;
                        }
                        n += 1;
                    }
                    let noreply = n > 1 && n <= MAX_TOKENS && t[n - 1] == b"noreply";
                    let args = &t[..n.min(MAX_TOKENS) - usize::from(noreply)];
                    let overflow = n > MAX_TOKENS;
                    let mark = self.out.len();

                    let step = match cmd {
                        "set" | "add" | "replace" | "append" | "prepend" | "cas" => {
                            self.text_store(cmd, args, overflow, buf, used)
                        }
                        _ => {
                            if overflow {
                                self.out.extend_from_slice(BAD_FORMAT);
                                Step::Done(used)
                            } else {
                                self.text_simple(cmd, args, used)
                            }
                        }
                    };
                    if noreply && !matches!(step, Step::Close) {
                        self.out.truncate(mark);
                    }
                    step
                }
            };
            if !matches!(step, Step::Need(_)) {
                self.store.stats.observe(cmd, start);
            }
            Ok(step)
        }

        async fn text_get<'a>(
            &mut self, keys: impl Iterator<Item = &'a [u8]> + Clone, touch: Option<u64>, with_cas: bool,
        ) -> Result<()> {
            // 先驗證全部的 key，避免送出一半才報錯
            let mut count = 0usize;
            if !keys.clone().all(|k| { count += 1; valid_key(k) }) {
                self.out.extend_from_slice(BAD_FORMAT);
                return Ok(());
            }
            if count == 0 {
                self.out.extend_from_slice(b"ERROR\r\n");
                return Ok(());
            }
            for key in keys {
                let found = match touch {
                    None => self.lookup(key),
                    Some(exp) => {
                        inc(&self.store.stats.cmd_touch);
                        let r = self.mutate(key, |s| s.touch(key, exp));
                        if let Ok(ref i) = r { self.count_get(i.is_some()); }
                        r
                    }
                };
                match found {
                    Ok(Some(i)) => write_value(&mut self.out, key, &i, with_cas),
                    Ok(None) => {}
                    Err(e) => {
                        // 對 client 而言讀取失敗等同未命中；詳情寫入 log 與錯誤計數
                        self.storage_error("get", &e);
                    }
                }
                self.flush_if_large().await?;
            }
            self.out.extend_from_slice(b"END\r\n");
            Ok(())
        }

        /// <cmd> <key> <flags> <exptime> <bytes> [cas]
        fn text_store(&mut self, cmd: &str, a: &[&[u8]], overflow: bool, buf: &[u8], used: usize) -> Step {
            let Some(len) = a.get(4).and_then(|b| parse_num::<u32>(b)).map(|l| l as usize) else {
                // 無法得知資料長度就無法重新同步，只能關閉連線，
                // 否則資料內容會被當成指令執行
                self.out.extend_from_slice(BAD_FORMAT);
                return Step::Close;
            };
            let total = used + len + 2;
            let is_cas = cmd == "cas";
            let expected = if is_cas { 6 } else { 5 };
            let parsed = (|| {
                if overflow || a.len() != expected || !valid_key(a[1]) { return None; }
                let cas = if is_cas { parse_num::<u64>(a[5])? } else { 0 };
                Some((parse_num::<u32>(a[2])?, parse_num::<i64>(a[3])?, cas))
            })();
            let Some((flags, exp, cas)) = parsed else {
                self.out.extend_from_slice(BAD_FORMAT);
                return Step::Done(total);
            };
            let key = a[1];
            if len > self.store.max_item() {
                self.too_large(cmd, key, len);
                // 新值存不進去時舊值也不該留著（與 memcached 相同）
                if cmd == "set" {
                    if let Err(e) = self.mutate(key, |s| s.delete(key, 0)) {
                        self.storage_error(cmd, &e);
                    }
                }
                self.out.extend_from_slice(TOO_LARGE);
                return Step::Done(total);
            }
            if buf.len() < total {
                return Step::Need(total);
            }
            if &buf[total - 2..total] != b"\r\n" {
                self.out.extend_from_slice(b"CLIENT_ERROR bad data chunk\r\n");
                return Step::Close;
            }
            let data = &buf[used..total - 2];
            let mode = match cmd {
                "add" => Mode::Add,
                "replace" => Mode::Replace,
                "append" => Mode::Append,
                "prepend" => Mode::Prepend,
                _ => Mode::Set,
            };
            inc(&self.store.stats.cmd_set);
            // cas unique 0 不會被發出，因此一定不相符
            let cas = if is_cas && cas == 0 { u64::MAX } else { cas };
            let r = self.mutate_with(key, data, |s| s.store(mode, key, flags, absolute_exptime(exp), data, cas));
            let reply: &[u8] = match r {
                Ok(Stored::Ok(_)) => b"STORED\r\n",
                Ok(Stored::NotStored) => b"NOT_STORED\r\n",
                Ok(Stored::Exists) => b"EXISTS\r\n",
                Ok(Stored::NotFound) => b"NOT_FOUND\r\n",
                Ok(Stored::TooLarge(size)) => { self.too_large(cmd, key, size); TOO_LARGE }
                Err(e) => { self.storage_error(cmd, &e); STORAGE_FAIL }
            };
            self.out.extend_from_slice(reply);
            Step::Done(total)
        }

        /// 不帶資料區塊的指令
        fn text_simple(&mut self, cmd: &'static str, a: &[&[u8]], used: usize) -> Step {
            let reply: &[u8] = match cmd {
                "incr" | "decr" => {
                    if a.len() != 3 || !valid_key(a[1]) {
                        BAD_FORMAT
                    } else if let Some(delta) = parse_num::<u64>(a[2]) {
                        match self.mutate(a[1], |s| s.arith(a[1], cmd == "incr", delta, None, 0)) {
                            Ok(Arith::Ok { value, .. }) => {
                                let _ = write!(self.out, "{value}\r\n");
                                b""
                            }
                            Ok(Arith::NonNumeric) =>
                                b"CLIENT_ERROR cannot increment or decrement non-numeric value\r\n",
                            Ok(_) => b"NOT_FOUND\r\n",
                            Err(e) => { self.storage_error(cmd, &e); STORAGE_FAIL }
                        }
                    } else {
                        b"CLIENT_ERROR invalid numeric delta argument\r\n"
                    }
                }
                "delete" => {
                    // 舊版 client 會送出 "delete <key> 0"
                    let ok = a.len() == 2 || (a.len() == 3 && a[2] == b"0");
                    if !ok || !valid_key(a[1]) {
                        BAD_FORMAT
                    } else {
                        inc(&self.store.stats.cmd_delete);
                        match self.mutate(a[1], |s| s.delete(a[1], 0)) {
                            Ok(Deleted::Ok) => b"DELETED\r\n",
                            Ok(_) => b"NOT_FOUND\r\n",
                            Err(e) => { self.storage_error(cmd, &e); STORAGE_FAIL }
                        }
                    }
                }
                "touch" => match (a.len(), a.get(2).and_then(|e| parse_num::<i64>(e))) {
                    (3, Some(exp)) if valid_key(a[1]) => {
                        inc(&self.store.stats.cmd_touch);
                        match self.mutate(a[1], |s| s.touch(a[1], absolute_exptime(exp))) {
                            Ok(Some(_)) => b"TOUCHED\r\n",
                            Ok(None) => b"NOT_FOUND\r\n",
                            Err(e) => { self.storage_error(cmd, &e); STORAGE_FAIL }
                        }
                    }
                    _ => BAD_FORMAT,
                },
                "flush_all" => {
                    let delay = if a.len() > 1 { parse_num::<i64>(a[1]) } else { Some(0) };
                    match delay {
                        None => BAD_FORMAT,
                        Some(d) => match self.flush_all(d) {
                            Ok(()) => b"OK\r\n",
                            Err(e) => { self.storage_error(cmd, &e); STORAGE_FAIL }
                        },
                    }
                }
                "stats" => {
                    if a.len() == 1 {
                        for (k, v) in self.stat_lines() {
                            let _ = write!(self.out, "STAT {k} {v}\r\n");
                        }
                    }
                    // items / slabs / settings 等子項目不適用，回傳空清單
                    b"END\r\n"
                }
                "version" => {
                    let _ = write!(self.out, "VERSION {}\r\n", crate::version::wire_version());
                    b""
                }
                "verbosity" => b"OK\r\n",
                _ if a[0].eq_ignore_ascii_case(b"quit") => return Step::Close,
                _ => {
                    tracing::debug!(cmd = %String::from_utf8_lossy(a[0]), "unknown command");
                    self.out.extend_from_slice(b"ERROR\r\n");
                    // meta set 帶有資料區塊，繼續解析會把資料當成指令
                    return if a[0] == b"ms" { Step::Close } else { Step::Done(used) };
                }
            };
            self.out.extend_from_slice(reply);
            Step::Done(used)
        }
    }
}

// ============================================================
// mod binary — Memcached 二進位協定
//
// PHP memcached 的 session handler 預設使用此協定；
// increment() 帶初始值也只有此協定支援。
// ============================================================
mod binary {
    use crate::config::MAX_KEY_LEN;
    use crate::error::{CacheError, Result};
    use crate::obs::inc;
    use crate::protocol::{Conn, Step};
    use crate::store::{Arith, Deleted, Item, Mode, Stored};
    use crate::time::absolute_exptime;
    use std::time::Instant;

    pub const MAGIC_REQ: u8 = 0x80;
    const MAGIC_RES: u8 = 0x81;
    const HEADER: usize = 24;
    /// incr/decr 的 exptime 為此值時，key 不存在不自動建立
    const NO_CREATE: u32 = 0xffff_ffff;

    const OK: u16 = 0x00;
    const NOT_FOUND: u16 = 0x01;
    const EXISTS: u16 = 0x02;
    const TOO_LARGE: u16 = 0x03;
    const INVALID: u16 = 0x04;
    const NOT_STORED: u16 = 0x05;
    const NON_NUMERIC: u16 = 0x06;
    const UNKNOWN_CMD: u16 = 0x81;
    const INTERNAL: u16 = 0x84;

    fn be16(b: &[u8]) -> u16 { u16::from_be_bytes([b[0], b[1]]) }
    fn be32(b: &[u8]) -> u32 { u32::from_be_bytes([b[0], b[1], b[2], b[3]]) }
    fn be64(b: &[u8]) -> u64 { (u64::from(be32(b)) << 32) | u64::from(be32(&b[4..])) }

    fn message(status: u16) -> &'static [u8] {
        match status {
            NOT_FOUND => b"Not found",
            EXISTS => b"Data exists for key.",
            TOO_LARGE => b"Too large.",
            INVALID => b"Invalid arguments",
            NOT_STORED => b"Not stored.",
            NON_NUMERIC => b"Non-numeric server-side value for incr or decr",
            UNKNOWN_CMD => b"Unknown command",
            _ => b"Internal error",
        }
    }

    /// 將 quiet 版指令對應到一般版：(opcode, quiet)
    fn normalize(op: u8) -> (u8, bool) {
        match op {
            0x09 => (0x00, true),               // GetQ
            0x0d => (0x0c, true),               // GetKQ
            0x11..=0x18 => (op - 0x10, true),   // SetQ..FlushQ
            0x19 | 0x1a => (op - 0x0b, true),   // AppendQ, PrependQ
            0x1e => (0x1d, true),               // GATQ
            0x24 => (0x23, true),               // GATKQ
            _ => (op, false),
        }
    }

    fn name(op: u8) -> &'static str {
        match op {
            0x00 | 0x0c => "get",
            0x01 => "set",
            0x02 => "add",
            0x03 => "replace",
            0x04 => "delete",
            0x05 => "incr",
            0x06 => "decr",
            0x08 => "flush_all",
            0x0a => "noop",
            0x0b => "version",
            0x0e => "append",
            0x0f => "prepend",
            0x10 => "stats",
            0x1b => "verbosity",
            0x1c => "touch",
            0x1d | 0x23 => "gat",
            _ => "other",
        }
    }

    #[derive(Clone, Copy)]
    struct Req<'a> { raw_op: u8, opaque: &'a [u8] }

    fn respond(out: &mut Vec<u8>, r: Req, status: u16, cas: u64, ext: &[u8], key: &[u8], val: &[u8]) {
        let body = (ext.len() + key.len() + val.len()) as u32;
        out.extend_from_slice(&[MAGIC_RES, r.raw_op]);
        out.extend_from_slice(&(key.len() as u16).to_be_bytes());
        out.extend_from_slice(&[ext.len() as u8, 0]);
        out.extend_from_slice(&status.to_be_bytes());
        out.extend_from_slice(&body.to_be_bytes());
        out.extend_from_slice(r.opaque);
        out.extend_from_slice(&cas.to_be_bytes());
        out.extend_from_slice(ext);
        out.extend_from_slice(key);
        out.extend_from_slice(val);
    }

    impl Conn {
        pub(crate) async fn binary(&mut self, buf: &[u8]) -> Result<Step> {
            if buf.len() < HEADER {
                return Ok(Step::Need(HEADER));
            }
            let req = Req { raw_op: buf[1], opaque: &buf[12..16] };
            let (op, quiet) = normalize(buf[1]);
            let (keylen, extlen) = (be16(&buf[2..]) as usize, buf[4] as usize);
            let body = be32(&buf[8..]) as usize;
            let cas = be64(&buf[16..]);
            let total = HEADER + body;

            if keylen + extlen > body || keylen > MAX_KEY_LEN {
                respond(&mut self.out, req, INVALID, 0, b"", b"", message(INVALID));
                return Ok(Step::Close);
            }
            let vallen = body - keylen - extlen;
            // 標頭與 key 到齊即可判斷是否過大，不必先收完整份資料
            if buf.len() < HEADER + extlen + keylen {
                return Ok(Step::Need(HEADER + extlen + keylen));
            }
            let ext = &buf[HEADER..HEADER + extlen];
            let key = &buf[HEADER + extlen..HEADER + extlen + keylen];
            if vallen > self.store.max_item() {
                self.too_large(name(op), key, vallen);
                if op == 0x01 && !key.is_empty() {
                    if let Err(e) = self.mutate(key, |s| s.delete(key, 0)) {
                        self.storage_error("set", &e);
                    }
                }
                respond(&mut self.out, req, TOO_LARGE, 0, b"", b"", message(TOO_LARGE));
                return Ok(Step::Done(total));
            }
            if buf.len() < total {
                return Ok(Step::Need(total));
            }
            let val = &buf[HEADER + extlen + keylen..total];

            let start = Instant::now();
            let step = if op == 0x07 || op == 0x17 {
                if !quiet {
                    respond(&mut self.out, req, OK, 0, b"", b"", b"");
                }
                Step::Close
            } else {
                match self.binary_dispatch(req, op, quiet, ext, key, val, cas) {
                    Ok(()) => {}
                    Err(e) => {
                        self.storage_error(name(op), &e);
                        respond(&mut self.out, req, INTERNAL, 0, b"", b"", message(INTERNAL));
                    }
                }
                Step::Done(total)
            };
            self.store.stats.observe(name(op), start);
            Ok(step)
        }

        #[allow(clippy::too_many_arguments)]
        fn binary_dispatch(
            &mut self, req: Req, op: u8, quiet: bool, ext: &[u8], key: &[u8], val: &[u8], cas: u64,
        ) -> std::result::Result<(), CacheError> {
            // 各指令的 extras 長度與是否需要 key
            let valid = match op {
                0x00 | 0x0c | 0x04 => ext.is_empty() && !key.is_empty(),
                0x01..=0x03 => ext.len() == 8 && !key.is_empty(),
                0x05 | 0x06 => ext.len() == 20 && !key.is_empty(),
                0x0e | 0x0f => ext.is_empty() && !key.is_empty(),
                0x1c | 0x1d | 0x23 => ext.len() == 4 && !key.is_empty(),
                0x08 => ext.is_empty() || ext.len() == 4,
                _ => true,
            };
            if !valid {
                respond(&mut self.out, req, INVALID, 0, b"", b"", message(INVALID));
                return Ok(());
            }
            let exp_at = |i: usize| absolute_exptime(i64::from(be32(&ext[i..])));

            match op {
                // Get / GetK / Touch / GAT / GATK
                0x00 | 0x0c | 0x1c | 0x1d | 0x23 => {
                    let found: Option<Item> = if matches!(op, 0x00 | 0x0c) {
                        self.lookup(key)?
                    } else {
                        inc(&self.store.stats.cmd_touch);
                        let r = self.mutate(key, |s| s.touch(key, exp_at(0)))?;
                        if op != 0x1c { self.count_get(r.is_some()); }
                        r
                    };
                    let k = if matches!(op, 0x0c | 0x23) { key } else { b"" };
                    match found {
                        Some(i) => {
                            let v = if op == 0x1c { b"" } else { i.data() };
                            respond(&mut self.out, req, OK, i.cas(), &i.flags().to_be_bytes(), k, v);
                        }
                        None if quiet => {}
                        None => {
                            let msg = if k.is_empty() { message(NOT_FOUND) } else { b"" };
                            respond(&mut self.out, req, NOT_FOUND, 0, b"", k, msg);
                        }
                    }
                }
                // Set / Add / Replace / Append / Prepend
                0x01..=0x03 | 0x0e | 0x0f => {
                    let mode = match op {
                        0x01 => Mode::Set,
                        0x02 => Mode::Add,
                        0x03 => Mode::Replace,
                        0x0e => Mode::Append,
                        _ => Mode::Prepend,
                    };
                    let (flags, exp) = if ext.len() == 8 { (be32(ext), exp_at(4)) } else { (0, 0) };
                    inc(&self.store.stats.cmd_set);
                    let r = self.mutate_with(key, val, |s| s.store(mode, key, flags, exp, val, cas))?;
                    let status = match r {
                        Stored::Ok(new_cas) => {
                            if !quiet { respond(&mut self.out, req, OK, new_cas, b"", b"", b""); }
                            return Ok(());
                        }
                        Stored::NotStored if mode == Mode::Add => EXISTS,
                        Stored::NotStored if mode == Mode::Replace => NOT_FOUND,
                        Stored::NotStored => NOT_STORED,
                        Stored::Exists => EXISTS,
                        Stored::NotFound => NOT_FOUND,
                        Stored::TooLarge(size) => { self.too_large(name(op), key, size); TOO_LARGE }
                    };
                    respond(&mut self.out, req, status, 0, b"", b"", message(status));
                }
                0x04 => {
                    inc(&self.store.stats.cmd_delete);
                    let status = match self.mutate(key, |s| s.delete(key, cas))? {
                        Deleted::Ok => {
                            if !quiet { respond(&mut self.out, req, OK, 0, b"", b"", b""); }
                            return Ok(());
                        }
                        Deleted::NotFound => NOT_FOUND,
                        Deleted::Exists => EXISTS,
                    };
                    respond(&mut self.out, req, status, 0, b"", b"", message(status));
                }
                0x05 | 0x06 => {
                    let create = (be32(&ext[16..]) != NO_CREATE).then(|| (be64(&ext[8..]), exp_at(16)));
                    let status = match self.mutate(key, |s| s.arith(key, op == 0x05, be64(ext), create, cas))? {
                        Arith::Ok { value, cas } => {
                            if !quiet { respond(&mut self.out, req, OK, cas, b"", b"", &value.to_be_bytes()); }
                            return Ok(());
                        }
                        Arith::NotFound => NOT_FOUND,
                        Arith::NonNumeric => NON_NUMERIC,
                        Arith::Exists => EXISTS,
                    };
                    respond(&mut self.out, req, status, 0, b"", b"", message(status));
                }
                0x08 => {
                    let delay = if ext.is_empty() { 0 } else { i64::from(be32(ext)) };
                    self.flush_all(delay)?;
                    if !quiet { respond(&mut self.out, req, OK, 0, b"", b"", b""); }
                }
                0x0a | 0x1b => respond(&mut self.out, req, OK, 0, b"", b"", b""),
                0x0b => respond(&mut self.out, req, OK, 0, b"", b"", crate::version::wire_version().as_bytes()),
                0x10 => {
                    if key.is_empty() {
                        for (k, v) in self.stat_lines() {
                            respond(&mut self.out, req, OK, 0, b"", k.as_bytes(), v.as_bytes());
                        }
                    }
                    respond(&mut self.out, req, OK, 0, b"", b"", b"");
                }
                // 含 SASL（0x20..=0x22）：不支援驗證
                _ => respond(&mut self.out, req, UNKNOWN_CMD, 0, b"", b"", message(UNKNOWN_CMD)),
            }
            Ok(())
        }
    }
}

// ============================================================
// mod server — 生命週期管理
// ============================================================
mod server {
    use crate::config::ServerConfig;
    use crate::error::{CacheError, Result};
    use crate::obs::{self, inc, Stats};
    use crate::protocol::Conn;
    use crate::store::Store;
    use socket2::{Domain, Protocol, Socket, TcpKeepalive, Type};
    use std::future::Future;
    use std::net::SocketAddr;
    use std::sync::atomic::Ordering::Relaxed;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::{watch, Semaphore};
    use tracing::{error, info, warn};

    const DRAIN_TIMEOUT: Duration = Duration::from_secs(30);
    const SWEEP_BATCH: usize = 1000;
    const SWEEP_PAUSE: Duration = Duration::from_millis(100);

    fn listen(addr: SocketAddr, reuse_port: bool) -> std::io::Result<TcpListener> {
        let sock = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
        sock.set_reuse_address(true)?;
        if reuse_port {
            sock.set_reuse_port(true)?;
        }
        sock.set_nonblocking(true)?;
        sock.bind(&addr.into())?;
        sock.listen(1024)?;
        TcpListener::from_std(sock.into())
    }

    pub struct Server {
        cfg:       ServerConfig,
        store:     Arc<Store>,
        listeners: Vec<TcpListener>,
        #[cfg_attr(not(test), allow(dead_code))]
        pub addr:  SocketAddr,
    }

    #[derive(Clone)]
    struct Shared {
        store:        Arc<Store>,
        limit:        Arc<Semaphore>,
        shutdown:     watch::Receiver<bool>,
        threads:      usize,
        read_timeout: Option<Duration>,
    }

    impl Server {
        pub fn bind(cfg: ServerConfig) -> Result<Self> {
            obs::start_prometheus_exporter(SocketAddr::new(cfg.metrics_ip, cfg.metrics_port));
            let store = Arc::new(Store::open(
                &cfg.db_path,
                cfg.memory_mb as u64 * 1024 * 1024,
                cfg.idle_ttl_secs,
                cfg.max_disk_bytes,
                cfg.max_item_bytes,
                Arc::new(Stats::new()),
            )?);

            let want = SocketAddr::new(cfg.bind_ip, cfg.port);
            // 核心不支援 SO_REUSEPORT 時退回單一 listener
            let (first, reuse) = match listen(want, true) {
                Ok(l) => (l, true),
                Err(_) => (listen(want, false)?, false),
            };
            let addr = first.local_addr()?;
            let mut listeners = vec![first];
            if reuse {
                for _ in 1..cfg.threads {
                    listeners.push(listen(addr, true)?);
                }
            }
            info!(%addr, version = crate::version::VERSION, threads = cfg.threads,
                  listeners = listeners.len(), max_connections = cfg.max_connections,
                  max_disk_bytes = cfg.max_disk_bytes, max_item_bytes = cfg.max_item_bytes,
                  items = store.items(), "rdiskcached ready");
            Ok(Self { cfg, store, listeners, addr })
        }

        pub async fn serve(self, shutdown: impl Future<Output = ()>) -> Result<()> {
            let (tx, rx) = watch::channel(false);
            let limit = Arc::new(Semaphore::new(self.cfg.max_connections));
            let shared = Shared {
                store: self.store.clone(),
                limit: limit.clone(),
                shutdown: rx,
                threads: self.cfg.threads,
                read_timeout: self.cfg.read_timeout,
            };
            let mut tasks: Vec<_> = self.listeners.into_iter()
                .map(|l| tokio::spawn(accept_loop(l, shared.clone())))
                .collect();
            tasks.push(tokio::spawn(maintain_loop(self.store.clone())));
            let sweeper = self.cfg.sweep_interval
                .map(|t| tokio::spawn(sweep_loop(self.store.clone(), t, shared.shutdown.clone())));

            shutdown.await;
            info!("shutting down, draining connections");
            for t in &tasks {
                t.abort();
            }
            // 通知所有連線：處理完手上的請求就關閉，閒置連線立即結束
            let _ = tx.send(true);
            let all = self.cfg.max_connections as u32;
            if tokio::time::timeout(DRAIN_TIMEOUT, limit.acquire_many(all)).await.is_err() {
                warn!("some connections did not finish in time");
            }
            if let Some(s) = sweeper {
                let _ = s.await;
            }
            self.store.close().inspect_err(|e| {
                error!(error = %e, "flush on shutdown FAILED — recent writes may be lost");
            })?;
            info!("shutdown complete");
            Ok(())
        }
    }

    async fn accept_loop(listener: TcpListener, shared: Shared) {
        loop {
            match listener.accept().await {
                Ok((sock, peer)) => spawn_conn(sock, peer, &shared),
                Err(e) => {
                    // fd 耗盡等問題會持續發生，稍等避免空轉
                    error!(error = %e, "accept() failed");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
    }

    struct ConnGuard(Arc<Store>);
    impl Drop for ConnGuard {
        fn drop(&mut self) {
            self.0.stats.curr_connections.fetch_sub(1, Relaxed);
        }
    }

    fn spawn_conn(sock: TcpStream, peer: SocketAddr, shared: &Shared) {
        let stats = &shared.store.stats;
        let Ok(permit) = shared.limit.clone().try_acquire_owned() else {
            inc(&stats.errors);
            warn!(%peer, "connection limit reached, rejecting");
            let _ = sock.try_write(b"SERVER_ERROR too many open connections\r\n");
            return;
        };
        inc(&stats.total_connections);
        inc(&stats.curr_connections);
        let guard = ConnGuard(shared.store.clone());

        let _ = sock.set_nodelay(true);
        let ka = TcpKeepalive::new()
            .with_time(Duration::from_secs(60))
            .with_interval(Duration::from_secs(10));
        let _ = socket2::SockRef::from(&sock).set_tcp_keepalive(&ka);

        let mut conn = Conn::new(
            sock, shared.store.clone(), shared.threads, shared.read_timeout, shared.shutdown.clone(),
        );
        tokio::spawn(async move {
            match conn.run().await {
                Ok(()) | Err(CacheError::Disconnected | CacheError::Timeout) => {}
                Err(e) => tracing::debug!(%peer, error = %e, "connection closed with error"),
            }
            drop(guard);
            drop(permit);
        });
    }

    async fn maintain_loop(store: Arc<Store>) {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            tick.tick().await;
            let st = store.clone();
            // 每秒 fsync 一次：斷電最多遺失約 1 秒的寫入
            let r = tokio::task::spawn_blocking(move || {
                st.stats.publish(st.items(), st.bytes(), st.disk_usage());
                st.sync()
            }).await;
            if let Ok(Err(e)) = r {
                error!(error = %e, "periodic sync failed");
            }
        }
    }

    /// 低優先度地走訪整個資料庫，回收過期與已 flush 的項目
    async fn sweep_loop(store: Arc<Store>, interval: Duration, mut shutdown: watch::Receiver<bool>) {
        let mut cursor = None;
        let mut pause = interval;
        loop {
            tokio::select! {
                _ = tokio::time::sleep(pause) => {}
                _ = shutdown.wait_for(|s| *s) => return,
            }
            let st = store.clone();
            let mut cur = cursor.take();
            let res = tokio::task::spawn_blocking(move || {
                let r = st.sweep(&mut cur, SWEEP_BATCH);
                (r, cur)
            }).await;
            pause = match res {
                Ok((Ok((0, _)), _)) => interval,
                Ok((Ok((scanned, removed)), c)) => {
                    cursor = c;
                    // 垃圾很多時加速回收
                    if removed * 2 > scanned { Duration::from_millis(1) } else { SWEEP_PAUSE }
                }
                Ok((Err(e), _)) => { error!(error = %e, "sweep failed"); interval }
                Err(_) => interval,
            };
        }
    }

    pub async fn run(cfg: ServerConfig) -> Result<()> {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate())?;
        let mut int = signal(SignalKind::interrupt())?;
        Server::bind(cfg)
            .inspect_err(|e| error!(error = %e, "startup failed"))?
            .serve(async move {
                tokio::select! {
                    _ = term.recv() => info!("SIGTERM received"),
                    _ = int.recv()  => info!("SIGINT received"),
                }
            })
            .await
    }
}

// ============================================================
// main
// ============================================================
use config::ServerConfig;
use std::fs::OpenOptions;
use std::io::IsTerminal;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::fmt::writer::BoxMakeWriter;

fn init_logging(cfg: &ServerConfig) -> Result<(), Box<dyn std::error::Error>> {
    // RUST_LOG 優先於設定檔的 debug
    let level = if cfg.debug { LevelFilter::DEBUG } else { LevelFilter::INFO };
    let filter = tracing_subscriber::EnvFilter::builder()
        .with_default_directive(level.into())
        .from_env_lossy();
    let writer = match cfg.log_path {
        Some(ref p) => BoxMakeWriter::new(OpenOptions::new().create(true).append(true).open(p)?),
        None => BoxMakeWriter::new(std::io::stderr),
    };
    let b = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(cfg.log_path.is_none() && std::io::stderr().is_terminal())
        .with_writer(writer);
    if cfg.log_json {
        tracing::subscriber::set_global_default(b.json().finish())?;
    } else {
        tracing::subscriber::set_global_default(b.finish())?;
    }
    Ok(())
}

/// 用法：rdiskcached [設定檔路徑]
///       rdiskcached --version
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args().nth(1).unwrap_or_else(|| config::DEFAULT_CONFIG_PATH.to_string());
    if path == "--version" || path == "-V" {
        println!("rdiskcached {}", version::VERSION);
        return Ok(());
    }
    let cfg = ServerConfig::load(&path).unwrap_or_else(|e| {
        eprintln!("ERROR: {e}");
        std::process::exit(1);
    });
    init_logging(&cfg)?;
    if cfg.daemonize {
        daemonize::Daemonize::new().working_directory("/tmp").start()?;
    }
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(cfg.threads)
        .enable_all()
        .build()?
        .block_on(server::run(cfg))?;
    Ok(())
}

// ============================================================
// 測試：每個協定測試都會自動啟動一個使用暫存目錄的 server
// ============================================================
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;
