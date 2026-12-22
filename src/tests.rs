use super::*;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

// ── 測試工具 ────────────────────────────────────────────────

static SEQ: AtomicU32 = AtomicU32::new(0);

struct TempDir(PathBuf);
impl TempDir {
    fn new() -> Self {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!("rdiskcached-test-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        Self(p)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn config(dir: &Path, extra: &str) -> ServerConfig {
    ServerConfig::parse(&format!(
        "[rdiskcached]\ndb_path = {:?}\nuse_memory = 16\nbind_ip = \"127.0.0.1\"\n\
         listen_port = 0\nthreads = 2\nmetrics_port = 0\n{extra}",
        dir.join("db")
    ))
    .expect("test config")
}

struct TestServer {
    addr: SocketAddr,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}
impl TestServer {
    fn start(dir: &TempDir, extra: &str) -> Self {
        let cfg = config(&dir.0, extra);
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let (tx, rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2).enable_all().build().expect("runtime");
            rt.block_on(async move {
                let s = server::Server::bind(cfg).expect("bind");
                tx.send(s.addr).expect("addr");
                s.serve(async { let _ = stopped.await; }).await.expect("serve");
            });
        });
        Self { addr: rx.recv().expect("server started"), stop: Some(stop), thread: Some(thread) }
    }
    fn client(&self) -> Client {
        let s = TcpStream::connect(self.addr).expect("connect");
        s.set_read_timeout(Some(Duration::from_secs(5))).expect("timeout");
        Client(s)
    }
    fn stop(&mut self) {
        if let Some(s) = self.stop.take() { let _ = s.send(()); }
        if let Some(t) = self.thread.take() { t.join().expect("server thread"); }
    }
}
impl Drop for TestServer {
    fn drop(&mut self) { self.stop(); }
}

struct Client(TcpStream);
impl Client {
    fn send(&mut self, b: impl AsRef<[u8]>) -> &mut Self {
        self.0.write_all(b.as_ref()).expect("write");
        self
    }
    /// 讀到與 want 等長的內容並比對
    fn expect(&mut self, want: impl AsRef<[u8]>) -> &mut Self {
        let want = want.as_ref();
        let mut got = vec![0; want.len()];
        self.0.read_exact(&mut got).expect("read");
        assert_eq!(String::from_utf8_lossy(&got), String::from_utf8_lossy(want));
        self
    }
    fn until(&mut self, end: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        let mut b = [0u8; 1];
        while !v.ends_with(end) {
            self.0.read_exact(&mut b).expect("read");
            v.push(b[0]);
        }
        v
    }
    fn expect_closed(&mut self) {
        let mut rest = Vec::new();
        let _ = self.0.read_to_end(&mut rest);
        assert!(rest.is_empty(), "unexpected: {:?}", String::from_utf8_lossy(&rest));
    }
    fn stat(&mut self, name: &str) -> u64 {
        self.send("stats\r\n");
        let s = String::from_utf8(self.until(b"END\r\n")).expect("utf8");
        s.lines().find_map(|l| l.strip_prefix(&format!("STAT {name} "))?.parse().ok()).expect("stat")
    }
    /// 送出二進位請求，回傳 (status, cas, extras, key, value)
    fn bin(&mut self, op: u8, ext: &[u8], key: &[u8], val: &[u8], cas: u64) -> Bin {
        self.send(bin_req(op, ext, key, val, cas));
        self.bin_read()
    }
    fn bin_read(&mut self) -> Bin {
        let mut h = [0u8; 24];
        self.0.read_exact(&mut h).expect("header");
        assert_eq!(h[0], 0x81);
        assert_eq!(&h[12..16], b"OPAQ");
        let (k, e) = (u16::from_be_bytes([h[2], h[3]]) as usize, h[4] as usize);
        let mut body = vec![0; u32::from_be_bytes([h[8], h[9], h[10], h[11]]) as usize];
        self.0.read_exact(&mut body).expect("body");
        Bin {
            op: h[1],
            status: u16::from_be_bytes([h[6], h[7]]),
            cas: u64::from_be_bytes(h[16..24].try_into().expect("cas")),
            ext: body[..e].to_vec(), key: body[e..e + k].to_vec(), val: body[e + k..].to_vec(),
        }
    }
}

#[derive(Debug)]
struct Bin { op: u8, status: u16, cas: u64, ext: Vec<u8>, key: Vec<u8>, val: Vec<u8> }

fn bin_req(op: u8, ext: &[u8], key: &[u8], val: &[u8], cas: u64) -> Vec<u8> {
    let mut v = vec![0x80, op];
    v.extend((key.len() as u16).to_be_bytes());
    v.extend([ext.len() as u8, 0, 0, 0]);
    v.extend(((ext.len() + key.len() + val.len()) as u32).to_be_bytes());
    v.extend(b"OPAQ");
    v.extend(cas.to_be_bytes());
    v.extend(ext); v.extend(key); v.extend(val);
    v
}

fn open_store(dir: &TempDir, max_bytes: u64) -> store::Store {
    let path = dir.0.join("db");
    store::Store::open(path.to_str().expect("path"), 8 << 20, 0, max_bytes, 2 << 20, Arc::new(obs::Stats::new()))
        .expect("open store")
}

fn eventually(what: &str, mut f: impl FnMut() -> bool) {
    let t = Instant::now();
    while !f() {
        assert!(t.elapsed() < Duration::from_secs(10), "timed out: {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

// ── 設定檔（測試真正的 ServerConfig）────────────────────────

const MINIMAL: &str = "[rdiskcached]\ndb_path='/tmp/x'\nuse_memory=128\nbind_ip='10.0.0.5'\nlisten_port=11211\nthreads=4\n";

#[test]
fn config_defaults() {
    let c = ServerConfig::parse(MINIMAL).expect("parse");
    assert_eq!((c.memory_mb, c.port, c.threads, c.debug), (128, 11211, 4, false));
    assert_eq!(c.metrics_ip, c.bind_ip, "metrics 預設跟隨 bind_ip，不對外開放");
    assert_eq!(c.read_timeout, None);
    assert_eq!(c.max_disk_bytes, 0);
    assert_eq!(c.max_item_bytes, 2 << 20);
}

#[test]
fn config_options_and_errors() {
    let c = ServerConfig::parse(&format!("{MINIMAL}debug=1\nmax_disk_mb=10\nread_timeout=5\nmetrics_ip='127.0.0.1'\n")).expect("parse");
    assert!(c.debug);
    assert_eq!(c.max_disk_bytes, 10 << 20);
    assert_eq!(c.read_timeout, Some(Duration::from_secs(5)));
    assert_eq!(c.metrics_ip.to_string(), "127.0.0.1");
    assert!(ServerConfig::parse(&MINIMAL.replace("threads=4", "threads=0")).expect("auto").threads >= 1);
    assert!(ServerConfig::parse(&MINIMAL.replace("10.0.0.5", "localhost!")).is_err());
    assert!(ServerConfig::parse(&MINIMAL.replace("use_memory=128", "use_memory=0")).is_err());
    let item = |mb: i64| ServerConfig::parse(&format!("{MINIMAL}max_item_mb={mb}\n")).map(|c| c.max_item_bytes);
    assert_eq!((item(1).expect("min"), item(16).expect("max")), (1 << 20, 16 << 20));
    assert!(item(0).is_err() && item(17).is_err() && item(-1).is_err());
    assert!(ServerConfig::parse("[rdiskcached]\n").is_err());
}

#[test]
fn wire_version_is_accepted_by_libmemcached() {
    let w = version::wire_version();
    assert_eq!(w.split('.').count(), 4, "{w}");
    assert!(w.split('.').all(|p| p.parse::<u8>().is_ok()), "每段上限 255: {w}");
}

#[test]
fn exptime_rules() {
    let now = time::now();
    assert_eq!(time::absolute_exptime(0), 0);
    assert_eq!(time::absolute_exptime(-1), 1);
    assert!((now + 30..=now + 31).contains(&time::absolute_exptime(30)));
    assert_eq!(time::absolute_exptime(2_592_001), 2_592_001);
    assert!(time::is_expired(1) && !time::is_expired(0) && !time::is_expired(now + 60));
    assert!(time::is_expired(now), "到期的那一秒就算過期");
}

// ── 文字協定 ────────────────────────────────────────────────

#[test]
fn text_basic_commands() {
    let d = TempDir::new();
    let s = TestServer::start(&d, "");
    let mut c = s.client();
    c.send("set k 7 0 5\r\nhello\r\n").expect("STORED\r\n");
    c.send("get k\r\n").expect("VALUE k 7 5\r\nhello\r\nEND\r\n");
    c.send("add k 0 0 1\r\nx\r\n").expect("NOT_STORED\r\n");
    c.send("replace k 1 0 1\r\nx\r\n").expect("STORED\r\n");
    c.send("append k 9 0 1\r\ny\r\nprepend k 9 0 1\r\nw\r\n").expect("STORED\r\nSTORED\r\n");
    c.send("get k\r\n").expect("VALUE k 1 3\r\nwxy\r\nEND\r\n");
    c.send("replace none 0 0 1\r\nx\r\nappend none 0 0 1\r\nx\r\n").expect("NOT_STORED\r\nNOT_STORED\r\n");
    c.send("delete k\r\ndelete k\r\n").expect("DELETED\r\nNOT_FOUND\r\n");
    c.send("set k 0 0 1\r\nx\r\ndelete k 0\r\n").expect("STORED\r\nDELETED\r\n");
    c.send("version\r\n").expect(format!("VERSION {}\r\n", version::wire_version()));
    c.send("verbosity 1\r\nbogus\r\nget\r\n").expect("OK\r\nERROR\r\nERROR\r\n");
    c.send("quit\r\n").expect_closed();
}

#[test]
fn keys_up_to_250_bytes() {
    let d = TempDir::new();
    let s = TestServer::start(&d, "");
    let mut c = s.client();
    for n in [113, 114, 250] {
        let k = "k".repeat(n);
        let v = "v".repeat(1024);
        c.send(format!("set {k} 4294967295 0 1024\r\n{v}\r\nget {k}\r\n"))
            .expect(format!("STORED\r\nVALUE {k} 4294967295 1024\r\n{v}\r\nEND\r\n"));
    }
    let k = "k".repeat(251);
    // 資料內容不可被當成指令
    c.send(format!("set {k} 0 0 9\r\nflush_all\r\nget {k}\r\nversion\r\n"))
        .expect("CLIENT_ERROR bad command line format\r\nCLIENT_ERROR bad command line format\r\nVERSION");
}

#[test]
fn multi_get_has_no_key_limit() {
    let d = TempDir::new();
    let s = TestServer::start(&d, "");
    let mut c = s.client();
    let (mut req, mut want) = (String::from("get"), String::new());
    for i in 0..5000 {
        c.send(format!("set key_{i} 0 0 4 noreply\r\n{i:04}\r\n"));
        req += &format!(" key_{i}");
        want += &format!("VALUE key_{i} 0 4\r\n{i:04}\r\n");
    }
    c.send(req + "\r\n").expect(want + "END\r\n");
}

#[test]
fn noreply_is_silent_for_every_command() {
    let d = TempDir::new();
    let s = TestServer::start(&d, "");
    let mut c = s.client();
    c.send("set n 0 0 1 noreply\r\n1\r\nadd n 0 0 1 noreply\r\n2\r\nreplace n 0 0 1 noreply\r\n5\r\n\
            append n 0 0 1 noreply\r\n0\r\nincr n 1 noreply\r\ndecr n 2 noreply\r\ntouch n 0 noreply\r\n\
            cas n 0 0 1 1 noreply\r\n9\r\ndelete zz noreply\r\ndelete zz 0 noreply\r\nget n\r\n")
        .expect("VALUE n 0 2\r\n49\r\nEND\r\n");
    c.send("flush_all noreply\r\nget n\r\n").expect("END\r\n");
}

#[test]
fn cas_flow() {
    let d = TempDir::new();
    let s = TestServer::start(&d, "");
    let mut c = s.client();
    c.send("set k 0 0 1\r\na\r\ngets k\r\n").expect("STORED\r\n");
    let r = String::from_utf8(c.until(b"END\r\n")).expect("utf8");
    let token = r.lines().next().expect("line").rsplit(' ').next().expect("token").to_string();
    c.send(format!("cas k 0 0 1 {token}\r\nb\r\n")).expect("STORED\r\n");
    c.send(format!("cas k 0 0 9 {token}\r\nflush_all\r\n")).expect("EXISTS\r\n");
    c.send(format!("cas none 0 0 1 {token}\r\nc\r\n")).expect("NOT_FOUND\r\n");
    c.send("cas k 0 0 1 0\r\nz\r\n").expect("EXISTS\r\n");
    c.send("get k\r\n").expect("VALUE k 0 1\r\nb\r\nEND\r\n");
}

#[test]
fn incr_decr_semantics() {
    let d = TempDir::new();
    let s = TestServer::start(&d, "");
    let mut c = s.client();
    c.send("set n 5 0 2\r\n10\r\nincr n 5\r\ndecr n 100\r\n").expect("STORED\r\n15\r\n0\r\n");
    c.send("get n\r\n").expect("VALUE n 5 1\r\n0\r\nEND\r\n");
    c.send("set n 0 0 20\r\n18446744073709551615\r\nincr n 2\r\n").expect("STORED\r\n1\r\n");
    c.send("set t 0 0 3\r\nabc\r\nincr t 1\r\n")
        .expect("STORED\r\nCLIENT_ERROR cannot increment or decrement non-numeric value\r\n");
    c.send("get t\r\n").expect("VALUE t 0 3\r\nabc\r\nEND\r\n");
    c.send("incr n abc\r\nincr none 1\r\nincr n\r\n").expect(
        "CLIENT_ERROR invalid numeric delta argument\r\nNOT_FOUND\r\nCLIENT_ERROR bad command line format\r\n");
}

#[test]
fn expiry_touch_and_gat() {
    let d = TempDir::new();
    let s = TestServer::start(&d, "");
    let mut c = s.client();
    c.send("set a 0 1 1\r\na\r\nset b 0 1 1\r\nb\r\nset c 0 1 1\r\nc\r\nset neg 0 -1 1\r\nx\r\n")
        .expect("STORED\r\nSTORED\r\nSTORED\r\nSTORED\r\n");
    c.send("touch b 100\r\ntouch none 1\r\ngat 100 c\r\nget neg\r\n")
        .expect("TOUCHED\r\nNOT_FOUND\r\nVALUE c 0 1\r\nc\r\nEND\r\nEND\r\n");
    std::thread::sleep(Duration::from_millis(2100));
    c.send("get a b c\r\n").expect("VALUE b 0 1\r\nb\r\nVALUE c 0 1\r\nc\r\nEND\r\n");
    c.send("add a 0 0 1\r\nn\r\n").expect("STORED\r\n");
}

#[test]
fn malformed_input_never_executes_payload() {
    let d = TempDir::new();
    let s = TestServer::start(&d, "");
    let mut c = s.client();
    c.send("set keep 0 0 1\r\n1\r\n").expect("STORED\r\n");
    // 長度無法解析 → 回報錯誤並關閉
    let mut x = s.client();
    x.send("set k 0 0 abc\r\nflush_all\r\n").expect("CLIENT_ERROR bad command line format\r\n").expect_closed();
    // 資料長度不符 → 回報錯誤並關閉
    let mut x = s.client();
    x.send("set k 0 0 2\r\nlonger\r\nflush_all\r\n").expect("CLIENT_ERROR bad data chunk\r\n").expect_closed();
    // flags 錯誤但長度正確 → 略過資料，連線可繼續使用
    c.send("set k zz 0 9\r\nflush_all\r\nget keep\r\n")
        .expect("CLIENT_ERROR bad command line format\r\nVALUE keep 0 1\r\n1\r\nEND\r\n");
}

#[test]
fn oversized_item_is_reported_and_connection_survives() {
    let d = TempDir::new();
    let s = TestServer::start(&d, "");
    let mut c = s.client();
    let max = 2 << 20;
    let n = max + 1;
    c.send("set k 0 0 3\r\nold\r\n").expect("STORED\r\n");
    c.send(format!("set k 0 0 {n}\r\n")).send(vec![b'x'; n]).send("\r\nget k\r\n")
        .expect("SERVER_ERROR object too large for cache\r\nEND\r\n");
    c.send(format!("set k 0 0 {max}\r\n")).send(vec![b'x'; max]).send("\r\n").expect("STORED\r\n");
    c.send("append k 0 0 1\r\ny\r\n").expect("SERVER_ERROR object too large for cache\r\n");
    assert_eq!(c.stat("store_too_large"), 2);
    // noreply 不回應，但仍要計數
    c.send(format!("set k 0 0 {n} noreply\r\n")).send(vec![b'x'; n]).send("\r\nappend k 0 0 1\r\ny\r\n")
        .expect("NOT_STORED\r\n");
    assert_eq!(c.stat("store_too_large"), 3);
}

#[test]
fn max_item_mb_applies_to_both_protocols() {
    let d = TempDir::new();
    // use_memory = 16：16MB 的資料放不進記憶體層，必須能從磁碟讀回
    let mut s = TestServer::start(&d, "max_item_mb = 16\n");
    let max = 16 << 20;
    let big: Vec<u8> = (0..max).map(|i| (i % 251) as u8).collect();
    let mut c = s.client();
    c.send(format!("set t 0 0 {max}\r\n")).send(&big).send("\r\n").expect("STORED\r\n");
    c.send("append t 0 0 1\r\ny\r\n").expect("SERVER_ERROR object too large for cache\r\n");
    assert_eq!(c.bin(0x01, &[0; 8], b"b", &big, 0).status, 0);
    assert_eq!(c.bin(0x0e, b"", b"b", b"y", 0).status, 3, "合併後超過上限");
    assert_eq!(c.stat("store_too_large"), 2);
    for k in [&b"t"[..], b"b"] {
        assert!(c.bin(0x00, b"", k, b"", 0).val == big, "內容必須相同");
    }
    drop(c);
    s.stop();

    // 調低上限：舊資料仍可讀取，但不能再加大
    let s = TestServer::start(&d, "max_item_mb = 1\n");
    let mut c = s.client();
    assert!(c.bin(0x00, b"", b"t", b"", 0).val == big);
    c.send("append t 0 0 1\r\ny\r\n").expect("SERVER_ERROR object too large for cache\r\n");
    assert_eq!(c.bin(0x01, &[0; 8], b"b", &big[..(1 << 20) + 1], 0).status, 3);
    assert_eq!(c.bin(0x00, b"", b"b", b"", 0).status, 1, "set 失敗後舊值不可留著");
}

#[test]
fn log_key_is_short_and_escaped() {
    assert_eq!(obs::log_key(b"memc.sess.key.0123456789abcdef"), "memc.ses");
    assert_eq!(obs::log_key(b"a\nWARN fake"), "a\\nWARN f");
    assert_eq!(obs::log_key(b""), "");
}

#[test]
fn pipelined_requests_after_large_item_are_kept() {
    let d = TempDir::new();
    let s = TestServer::start(&d, "");
    let mut c = s.client();
    let n = 1 << 20;
    let mut req = format!("set k 0 0 {n}\r\n").into_bytes();
    req.resize(req.len() + n, b'x');
    req.extend_from_slice(b"\r\nset a 0 0 1\r\n1\r\nget a\r\n");
    c.send(req).expect("STORED\r\nSTORED\r\nVALUE a 0 1\r\n1\r\nEND\r\n");
}

#[test]
fn endless_line_is_cut_off() {
    let d = TempDir::new();
    let s = TestServer::start(&d, "");
    let mut c = s.client();
    c.send(vec![b'a'; 2049]).expect("CLIENT_ERROR line too long\r\n");
}

#[test]
fn requests_split_at_every_byte() {
    let d = TempDir::new();
    let s = TestServer::start(&d, "");
    let mut c = s.client();
    c.0.set_nodelay(true).expect("nodelay");
    for b in b"set k 0 0 7\r\na\r\nb\r\nc\r\nget k\r\n" {
        c.send([*b]);
        std::thread::sleep(Duration::from_millis(1));
    }
    c.expect("STORED\r\nVALUE k 0 7\r\na\r\nb\r\nc\r\nEND\r\n");
}

#[test]
fn stats_and_flush() {
    let d = TempDir::new();
    let s = TestServer::start(&d, "");
    let mut c = s.client();
    c.send("set a 0 0 1\r\n1\r\nset a 0 0 1\r\n2\r\nset b 0 0 1\r\n3\r\nget a zz\r\n")
        .expect("STORED\r\nSTORED\r\nSTORED\r\nVALUE a 0 1\r\n2\r\nEND\r\n");
    assert_eq!((c.stat("curr_items"), c.stat("get_hits"), c.stat("get_misses")), (2, 1, 1));
    {
        let mut x = s.client();
        assert_eq!(x.stat("curr_connections"), 2);
    }
    eventually("connection count drops", || c.stat("curr_connections") == 1);
    c.send("flush_all\r\n").expect("OK\r\n");
    assert_eq!(c.stat("curr_items"), 0);
    c.send("get a b\r\nset a 0 0 1\r\n9\r\ndelete b\r\n").expect("END\r\nSTORED\r\nNOT_FOUND\r\n");
    assert_eq!(c.stat("curr_items"), 1);
    c.send("flush_all 1\r\nget a\r\n").expect("OK\r\nVALUE a 0 1\r\n9\r\nEND\r\n");
    eventually("delayed flush", || c.stat("curr_items") == 0);
}

// ── 二進位協定 ──────────────────────────────────────────────

#[test]
fn binary_protocol() {
    let d = TempDir::new();
    let s = TestServer::start(&d, "");
    let mut c = s.client();
    let ext = |flags: u32, exp: u32| [flags.to_be_bytes(), exp.to_be_bytes()].concat();
    let arith = |delta: u64, init: u64, exp: u32| {
        [&delta.to_be_bytes()[..], &init.to_be_bytes(), &exp.to_be_bytes()].concat()
    };
    let set = c.bin(0x01, &ext(9, 0), b"k", b"v1", 0);
    assert_eq!(set.status, 0);
    let get = c.bin(0x0c, b"", b"k", b"", 0);
    assert_eq!((get.key.as_slice(), get.val.as_slice(), get.cas), (&b"k"[..], &b"v1"[..], set.cas));
    assert_eq!(get.ext, 9u32.to_be_bytes());
    assert_eq!(c.bin(0x01, &ext(0, 0), b"k", b"v2", set.cas).status, 0);
    assert_eq!(c.bin(0x01, &ext(0, 0), b"k", b"v3", set.cas).status, 2, "舊 cas");
    assert_eq!(c.bin(0x02, &ext(0, 0), b"k", b"x", 0).status, 2, "add 已存在");
    assert_eq!(c.bin(0x03, &ext(0, 0), b"none", b"x", 0).status, 1, "replace 不存在");
    assert_eq!(c.bin(0x0e, b"", b"k", b"!", 0).status, 0);
    assert_eq!(c.bin(0x00, b"", b"k", b"", 0).val, b"v2!");
    assert_eq!(c.bin(0x05, &arith(1, 0, 0), b"k", b"", 0).status, 6, "非數字");
    assert_eq!(c.bin(0x05, &arith(1, 50, u32::MAX), b"n", b"", 0).status, 1, "不自動建立");
    assert_eq!(c.bin(0x05, &arith(1, 50, 0), b"n", b"", 0).val, 50u64.to_be_bytes());
    assert_eq!(c.bin(0x05, &arith(3, 50, 0), b"n", b"", 0).val, 53u64.to_be_bytes());
    assert_eq!(c.bin(0x1c, &60u32.to_be_bytes(), b"n", b"", 0).status, 0);
    assert_eq!(c.bin(0x04, b"", b"n", b"", 0).status, 0);
    assert_eq!(c.bin(0x04, b"", b"n", b"", 0).status, 1);
    assert_eq!(c.bin(0x20, b"", b"", b"", 0).status, 0x81, "未支援的指令");
    assert_eq!(c.bin(0x01, b"", b"k", b"x", 0).status, 4, "缺少 extras");

    // quiet：成功的 SetQ 與未命中的 GetKQ 不回應
    c.send(bin_req(0x11, &ext(0, 0), b"q", b"1", 0));
    c.send(bin_req(0x0d, b"", b"none", b"", 0));
    c.send(bin_req(0x0d, b"", b"q", b"", 0));
    c.send(bin_req(0x0a, b"", b"", b"", 0));
    let (a, b) = (c.bin_read(), c.bin_read());
    assert_eq!((a.op, a.val.as_slice(), b.op), (0x0d, &b"1"[..], 0x0a));

    let huge = vec![0u8; (2 << 20) + 1];
    assert_eq!(c.bin(0x01, &ext(0, 0), b"k", &huge, 0).status, 3);
    assert_eq!(c.bin(0x0b, b"", b"", b"", 0).val, version::wire_version().as_bytes());

    // 同一份資料可由文字協定讀取
    s.client().send("get q\r\n").expect("VALUE q 0 1\r\n1\r\nEND\r\n");
}

// ── 生命週期 ────────────────────────────────────────────────

#[test]
fn data_and_flush_survive_restart_and_shutdown_is_fast() {
    let d = TempDir::new();
    let mut s = TestServer::start(&d, "");
    let mut c = s.client();
    c.send("set old 0 0 1\r\n1\r\nflush_all\r\nset new 3 0 1\r\n2\r\n").expect("STORED\r\nOK\r\nSTORED\r\n");
    let t = Instant::now();
    s.stop(); // c 仍連著且閒置
    assert!(t.elapsed() < Duration::from_secs(5), "閒置連線不可拖住關機");
    c.expect_closed();
    let s = TestServer::start(&d, "");
    let mut c = s.client();
    c.send("get old new\r\n").expect("VALUE new 3 1\r\n2\r\nEND\r\n");
    assert_eq!(c.stat("curr_items"), 1);
}

#[test]
fn connection_limit_and_read_timeout() {
    let d = TempDir::new();
    let s = TestServer::start(&d, "max_connections = 1\nread_timeout = 1\n");
    let mut c = s.client();
    c.send("version\r\n").expect("VERSION");
    s.client().expect("SERVER_ERROR too many open connections\r\n");
    c.until(b"\r\n");
    c.expect_closed();
    // 名額已釋放
    eventually("slot released", || {
        let mut x = s.client();
        x.send("version\r\n");
        let mut b = [0u8; 7];
        x.0.read_exact(&mut b).is_ok() && &b == b"VERSION"
    });
}

// ── 儲存層 ──────────────────────────────────────────────────

use store::{Arith, Mode, Stored};

#[test]
fn sweep_reclaims_expired_and_flushed() {
    let d = TempDir::new();
    let s = open_store(&d, 0);
    let soon = time::now() + 1;
    for i in 0..50 {
        s.store(Mode::Set, format!("e{i}").as_bytes(), 0, soon, b"x", 0).expect("set");
        s.store(Mode::Set, format!("f{i}").as_bytes(), 0, 0, b"x", 0).expect("set");
    }
    std::thread::sleep(Duration::from_millis(2000));
    let mut cur = None;
    assert_eq!(s.sweep(&mut cur, 1000).expect("sweep"), (100, 50));
    assert_eq!(s.items(), 50);
    s.flush_all().expect("flush");
    s.store(Mode::Set, b"keep", 0, 0, b"x", 0).expect("set");
    cur = None;
    assert_eq!(s.sweep(&mut cur, 1000).expect("sweep"), (51, 50));
    assert_eq!((s.items(), s.bytes()), (1, 4 + 20 + 1));
}

#[test]
fn disk_limit_is_enforced_and_prefers_old_items() {
    let d = TempDir::new();
    let limit = 4 << 20;
    let s = open_store(&d, limit);
    let v = vec![7u8; 4096];
    for i in 0..4000 {
        s.store(Mode::Set, format!("k{i}").as_bytes(), 0, 0, &v, 0).expect("set");
        assert!(s.bytes() <= limit + limit / 20, "bytes={}", s.bytes());
    }
    let alive = |r: std::ops::Range<i32>| r.filter(|i| s.load(format!("k{i}").as_bytes()).expect("load").is_some()).count();
    let (old, new) = (alive(0..1000), alive(3000..4000));
    assert!(new > old, "old={old} new={new}");
}

#[test]
fn counters_are_rebuilt_after_unclean_stop() {
    let d = TempDir::new();
    let (items, bytes) = {
        let s = open_store(&d, 0);
        for i in 0..100 { s.store(Mode::Set, &[b'k', i], 0, 0, b"value", 0).expect("set"); }
        (s.items(), s.bytes()) // 沒有呼叫 close()
    };
    let s = open_store(&d, 0);
    assert_eq!((s.items(), s.bytes()), (items, bytes));
}

#[test]
fn concurrent_incr_loses_nothing() {
    let d = TempDir::new();
    let s = Arc::new(open_store(&d, 0));
    s.store(Mode::Set, b"n", 0, 0, b"0", 0).expect("set");
    std::thread::scope(|sc| {
        for _ in 0..8 {
            sc.spawn(|| for _ in 0..500 {
                assert!(matches!(s.arith(b"n", true, 1, None, 0), Ok(Arith::Ok { .. })));
            });
        }
    });
    assert_eq!(s.load(b"n").expect("load").expect("item").data(), b"4000");
}

/// 舊版的競態：get 從磁碟載入時，若剛好有 delete / set，舊值會留在記憶體
#[test]
fn deleted_or_overwritten_values_never_come_back() {
    let d = TempDir::new();
    let s = open_store(&d, 0);
    let done = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|sc| {
        for _ in 0..3 {
            sc.spawn(|| while !done.load(Ordering::Relaxed) {
                s.drop_from_memory(b"k"); // 強迫走磁碟載入路徑
                let _ = match s.cached(b"k") { Some(i) => i, None => s.load(b"k").expect("load") };
            });
        }
        for i in 0..5000u32 {
            let v = i.to_string();
            assert!(matches!(s.store(Mode::Set, b"k", 0, 0, v.as_bytes(), 0), Ok(Stored::Ok(_))));
            assert_eq!(s.load(b"k").expect("load").expect("item").data(), v.as_bytes());
            s.delete(b"k", 0).expect("delete");
            assert!(s.load(b"k").expect("load").is_none());
        }
        done.store(true, Ordering::Relaxed);
    });
}
