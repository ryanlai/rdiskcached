//! rdiskcached 效能測試：自動啟動 server（暫存目錄、隨機 port），經由 TCP 實際量測。
//!
//!   cargo bench                                   全部
//!   cargo bench -- get                            只跑名稱含 get 的項目
//!   RDISKCACHED_ADDR=127.0.0.1:11211 cargo bench  改測已在執行的 server（可用來對照 memcached）
//!
//! 指定 RDISKCACHED_ADDR 時會寫入約 80MB 的 bench:* 資料，請勿指向正式環境。

use criterion::{criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Barrier;
use std::time::{Duration, Instant};

const HOT_KEYS: u64 = 1_000;
/// 80MB 資料對 32MB 記憶體預算：大部分讀取必須走磁碟
const COLD_KEYS: u64 = 80_000;
const MEMORY_MB: u32 = 32;
const VALUE: usize = 1024;

struct Server {
    addr: String,
    child: Option<(Child, PathBuf)>,
}

impl Server {
    fn start() -> Self {
        if let Ok(addr) = std::env::var("RDISKCACHED_ADDR") {
            return Self { addr, child: None };
        }
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let dir = std::env::temp_dir().join(format!("rdiskcached-bench-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let conf = dir.join("bench.conf");
        std::fs::write(&conf, format!(
            "[rdiskcached]\ndb_path = {:?}\nuse_memory = {MEMORY_MB}\nbind_ip = \"127.0.0.1\"\n\
             listen_port = {port}\nthreads = 0\nmetrics_port = 0\n", dir.join("db"),
        )).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_rdiskcached"))
            .arg(&conf).stderr(Stdio::null()).spawn().unwrap();
        let s = Self { addr: format!("127.0.0.1:{port}"), child: Some((child, dir)) };
        let t = Instant::now();
        while TcpStream::connect(&s.addr).is_err() {
            assert!(t.elapsed() < Duration::from_secs(10), "server did not start");
            std::thread::sleep(Duration::from_millis(20));
        }
        s
    }
    fn client(&self) -> Client {
        let sock = TcpStream::connect(&self.addr).unwrap();
        sock.set_nodelay(true).unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        Client { sock, buf: vec![0; 256 * 1024] }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some((mut c, dir)) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

struct Client { sock: TcpStream, buf: Vec<u8> }

impl Client {
    /// 送出請求並讀到 end 為止，回傳回應長度
    fn call(&mut self, req: &[u8], end: &[u8]) -> usize {
        self.sock.write_all(req).unwrap();
        let mut n = 0;
        loop {
            let r = self.sock.read(&mut self.buf[n..]).unwrap();
            assert!(r > 0, "connection closed");
            n += r;
            if self.buf[..n].ends_with(end) {
                return n;
            }
            assert!(!self.buf[..n].ends_with(b"ERROR\r\n"), "server returned an error");
        }
    }
    fn set(&mut self, key: &str, value: &[u8]) {
        let mut req = format!("set {key} 0 0 {}\r\n", value.len()).into_bytes();
        req.extend_from_slice(value);
        req.extend_from_slice(b"\r\n");
        self.call(&req, b"STORED\r\n");
    }
    fn get(&mut self, key: &str, len: usize) {
        let n = self.call(format!("get {key}\r\n").as_bytes(), b"END\r\n");
        assert!(n > len, "unexpected miss: {key}");
    }
}

/// 不易壓縮的內容，避免磁碟壓縮讓結果過度樂觀
fn value(len: usize) -> Vec<u8> {
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    (0..len).map(|_| { x ^= x << 13; x ^= x >> 7; x ^= x << 17; b'!' + (x % 90) as u8 }).collect()
}

struct Rng(u64);
impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

/// 單一連線的往返延遲
fn latency(c: &mut Criterion, s: &Server) {
    let mut g = c.benchmark_group("latency");
    let mut cl = s.client();
    let mut rng = Rng(1);

    for len in [100, VALUE, 100 * 1024] {
        let v = value(len);
        for i in 0..20 { cl.set(&format!("bench:v{len}:{i}"), &v); }
        g.throughput(Throughput::Bytes(len as u64));
        g.bench_function(BenchmarkId::new("get", len), |b| {
            b.iter(|| cl.get(&format!("bench:v{len}:{}", rng.below(20)), len));
        });
        g.bench_function(BenchmarkId::new("set", len), |b| {
            b.iter(|| cl.set(&format!("bench:v{len}:{}", rng.below(20)), &v));
        });
    }

    g.throughput(Throughput::Elements(1));
    g.bench_function("get_miss", |b| b.iter(|| cl.call(b"get bench:none\r\n", b"END\r\n")));
    cl.set("bench:n", b"0");
    g.bench_function("incr", |b| b.iter(|| cl.call(b"incr bench:n 1\r\n", b"\r\n")));

    // 相當於 PHP 的 getMulti()
    let v = value(100);
    let mut req = String::from("get");
    for i in 0..100 {
        cl.set(&format!("bench:m{i}"), &v);
        req += &format!(" bench:m{i}");
    }
    req += "\r\n";
    g.throughput(Throughput::Elements(100));
    g.bench_function("multi_get_100", |b| b.iter(|| cl.call(req.as_bytes(), b"END\r\n")));
    g.finish();
}

/// 多條連線同時操作的總吞吐量
fn concurrent(c: &mut Criterion, s: &Server) {
    let v = value(VALUE);
    let mut cl = s.client();
    for i in 0..COLD_KEYS { cl.set(&format!("bench:c{i}"), &v); }
    for i in 0..HOT_KEYS { cl.set(&format!("bench:h{i}"), &v); }

    let mut g = c.benchmark_group("concurrent");
    g.throughput(Throughput::Elements(1));
    g.measurement_time(Duration::from_secs(8)).sample_size(20);
    for conns in [1u64, 8, 32] {
        for (name, prefix, keys, write) in [
            ("get_hot", 'h', HOT_KEYS, false),
            ("get_cold", 'c', COLD_KEYS, false),
            ("set", 'h', HOT_KEYS, true),
        ] {
            let mut clients: Vec<_> = (0..conns).map(|_| s.client()).collect();
            let v = &v;
            g.bench_function(BenchmarkId::new(name, conns), |b| {
                b.iter_custom(|iters| {
                    let start = Barrier::new(conns as usize + 1);
                    std::thread::scope(|sc| {
                        for (id, cl) in clients.iter_mut().enumerate() {
                            let id = id as u64;
                            // 將 iters 次操作平均分給各連線
                            let n = iters / conns + u64::from(id < iters % conns);
                            let start = &start;
                            sc.spawn(move || {
                                let mut rng = Rng((id + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ iters);
                                start.wait();
                                for _ in 0..n {
                                    let key = format!("bench:{prefix}{}", rng.below(keys));
                                    if write { cl.set(&key, v) } else { cl.get(&key, VALUE) }
                                }
                            });
                        }
                        start.wait();
                        Instant::now()
                    }).elapsed()
                });
            });
        }
    }
    g.finish();
}

fn all(c: &mut Criterion) {
    let s = Server::start();
    latency(c, &s);
    concurrent(c, &s);
}

criterion_group!(benches, all);
criterion_main!(benches);
