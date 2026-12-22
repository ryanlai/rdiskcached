# rDiskcached

相容 Memcached 協定的磁碟快取伺服器（Rust）。記憶體層用 Moka，磁碟層用 fjall（LSM-tree）。
主要使用者是 PHP 網站，透過 `memcache` 與 `memcached` extension 連線。

請用繁體中文（台灣用語）回覆；程式註解、文件和 commit 訊息也用繁體中文。

## 環境

- **只支援 Linux**（unix signal、daemonize、SO_REUSEPORT），無法在 Windows 編譯。
  在 Windows 上請用 WSL 2，或推上 GitHub 由 CI 驗證。無法編譯時要明說沒有測試過。
- 最低 Rust 版本 1.90。避免使用只有新版才有、或新版已棄用的 API。
- `.gitattributes` 固定使用 LF 換行，不要改成 CRLF。

## 指令

```bash
cargo clippy --all-targets --locked
cargo test --locked                  # 會自動啟動 server，不需手動開
cargo build --release --locked
cargo bench                          # 效能測試，會自動啟動 server

# PHP 相容性測試（需 php-memcached、php-memcache；會清空快取）
./target/release/rdiskcached 測試用.conf &
php tests/php_compat.php 127.0.0.1 11211
```

PHP 相容性測試只能對測試用的 server 執行，**不可對正式環境執行**。

修改協定或儲存層之後，`cargo test` 和 PHP 相容性測試（174 項）都要全部通過。

## 程式結構

全部在 `src/main.rs`，以模組分隔；測試在 `src/tests.rs`。

| 模組 | 負責 |
|---|---|
| `config` | TOML 設定檔解析與驗證 |
| `version` | 版號 |
| `obs` | 計數器、Prometheus |
| `store` | 磁碟與記憶體兩層、過期清理、容量淘汰 |
| `protocol` | 連線迴圈，兩種協定共用的部分 |
| `text` / `binary` | Memcached 文字／二進位協定 |
| `server` | listener、背景工作、關機流程 |

## 不可破壞的規則

- **一致性**：同一個 key 的磁碟與記憶體異動，必須在同一把分段鎖內完成。
  `*_locked` 方法只能在持有該 key 的鎖時呼叫。
- **不可持有分段鎖時呼叫 `enforce_limit()`**，它會去鎖其他 key，會造成死結。
- **資料不可被當成指令執行**：無法得知資料長度時要關閉連線；知道長度時要略過整段資料。
- **`noreply` 不可有任何回應**，否則 client 之後的回應會全部錯位。
- **Prometheus 標籤只能用固定清單**，不可使用 client 傳來的字串。
- **log 不可寫入完整的 key**，PHP session 的 key 含有 session ID。請用 `obs::log_key()`。
- 可能讀碟的操作要經過 `blocking()` 或 `mutate()`，不要直接在 async 中執行。
- 正式程式碼禁止 `unwrap()` / `expect()`（clippy 會擋下），測試不受限。
- 行為有疑問時，以原版 memcached 的實際行為為準，並實際比對。

## 磁碟格式

每筆資料是 20 bytes 標頭加上內容，皆為 big-endian：
`[0..4] flags`、`[4..12] exptime`、`[12..20] cas`。

更動格式會讓使用者的舊資料無法讀取，必須先徵得同意，並在 CHANGELOG 註明不相容。

## 版號與發布

- 格式為 `年.月日.當日序號`，符合 Cargo 規範，**月日開頭的 0 要省略**：
  2026-12-22 第一版是 `26.1222.1`，2027-01-05 第一版是 `27.105.1`。
- 只改 `Cargo.toml` 一處，再執行 `cargo build --release`（不加 `--locked`）更新 `Cargo.lock`，兩個檔案一起提交。
- 回給 client 的版號由 `wire_version()` 拆成 `26.12.22.1`。libmemcached 不接受超過 255 的數字，
  直接回傳 `26.1222.1` 會讓 PHP 的 `getVersion()` 和 `getStats()` 失敗，不要「修正」它。
- 發布步驟：更新版號 → 更新 `CHANGELOG.md` → 測試通過 → 推送 → CI 綠燈後加標籤 `v版號`。
- 新增或修改設定時，`README.md` 的參數表和 `rdiskcached.conf` 要同步更新。

## 已知限制

- 單筆資料上限由 `max_item_mb` 設定，預設 2MB，最大 16MB；key 上限 250 bytes。
- 不支援 meta 指令（`mg`、`ms` 等）、SASL、TLS、UDP。
- `stats items`、`stats slabs` 只回傳空清單。
- 選用 fjall 而不是 sled：實測 sled 不歸還磁碟空間，200MB 上限長到近 2GB。不要換回去。
- 尚未驗證：RHEL 系列、ARM、連續多日的高流量運作。

## 待辦

- [x] 設定檔新增 `max_item_mb`，預設 2，並測試大型資料對記憶體與延遲的影響
- [x] 資料過大被拒絕時，log 記下 key（只記前 8 個字元）和大小
- [x] 新增 Prometheus 指標，統計資料過大被拒絕的次數
- [ ] README 加上「已測試的 client」和「不支援的功能」