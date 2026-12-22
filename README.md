# 🚀 rDiskcached

rDiskcached 是一款用 Rust 編寫、相容 Memcached 協定的磁碟快取伺服器。常用的資料放在記憶體（**Moka**），全部的資料保存在磁碟（**fjall**），所以程式當機或伺服器重啟之後，快取還在。

* 支援 Memcached 文字與二進位協定
* PHP 的 `memcache` 與 `memcached` extension 都可以直接連線，也能存放 PHP session
* 可設定磁碟資料量上限，超過時自動淘汰較舊的資料
* 過期資料由背景自動清理
* 內建 Prometheus metrics

版號以日期為準：`年.月日.當日序號`，例如 `26.1222.1`。各版本的變更請看 [CHANGELOG](CHANGELOG.md)。

---

## ⚠️ 使用前請先了解

* **沒有帳號密碼驗證**：只能綁定 `127.0.0.1` 或內網 IP，請勿開放到網際網路。
* **它是快取，不是資料庫**：程式當機不會遺失已寫入的資料，但主機突然斷電時，最多可能遺失約 1 秒的寫入；超過磁碟上限時，舊資料也會被淘汰。
* **純記憶體的 Memcached 比較快**：如果快取消失也無所謂，建議直接使用 Memcached。
* 單筆資料上限預設 2MB（可用 `max_item_mb` 調到 16MB），key 長度上限 250 bytes。

---

## 🛠️ 系統需求

* **作業系統**：Linux（Ubuntu / Debian / CentOS / RHEL 等），需使用 systemd
* **編譯環境**：Rust 1.90 以上，以及 git 與 C 編譯工具

Ubuntu / Debian 安裝編譯工具：
```bash
sudo apt install -y build-essential git curl
```

CentOS / RHEL：
```bash
sudo dnf install -y gcc git curl
```

安裝 Rust（系統套件庫的版本通常太舊，建議使用官方安裝程式；已安裝過則執行 `rustup update`）：
```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
. "$HOME/.cargo/env"
```

---

## 📦 安裝與部署步驟

### Step 1. 下載

```bash
git clone https://github.com/ryanlai/rdiskcached.git
cd rdiskcached
```

### Step 2. 編譯

```bash
cargo build --release --locked
```
*第一次編譯需要幾分鐘，完成後執行檔在 `target/release/rdiskcached`。*

### Step 3. 建立專屬帳號

```bash
sudo useradd --system --no-create-home --shell /usr/sbin/nologin rdiskcached
```

### Step 4. 安裝執行檔與設定檔

```bash
sudo install -m 755 target/release/rdiskcached /usr/local/bin/
sudo install -m 644 rdiskcached.conf /etc/
sudo install -m 644 rdiskcached.service /etc/systemd/system/
```
*資料目錄 `/var/lib/rdiskcached` 與 log 目錄 `/var/log/rdiskcached` 會由 systemd 自動建立。*

### Step 5. 調整設定檔

啟動之前，請依照自己的主機修改記憶體與磁碟上限，參數請看下方的[設定檔說明](#設定檔說明)：

```bash
sudo nano /etc/rdiskcached.conf
```

### Step 6. 啟動服務並設定開機自動啟動

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now rdiskcached
```

---

## ⬆️ 從舊版升級

資料格式與 2026 年 3～4 月發布的舊版（使用 sled）不相容，舊的快取資料無法沿用。請先停止舊版服務：

```bash
sudo systemctl stop rdiskcached
```

依照上面的步驟重新安裝，**設定檔與 service 檔也要一起更換**。確認新版運作正常之後，再刪除舊版的資料目錄：

```bash
sudo rm -r /var/lib/rdiskcache
```
*請注意舊版目錄是 `rdiskcache`，新版是 `rdiskcached`，差一個 `d`，不要刪錯了。*

---

## 🎯 驗證與測試

查看版本與服務狀態，看到綠色的 `active (running)` 就代表啟動成功：
```bash
rdiskcached --version
sudo systemctl status rdiskcached
```

如果啟動失敗，可以查看記錄：
```bash
sudo journalctl -u rdiskcached -n 50
sudo tail -n 50 /var/log/rdiskcached/rdiskcached.log
```

也可以用 `telnet` 連線測試，輸入 `stats` 查看伺服器狀態，`quit` 離開：
```bash
telnet 127.0.0.1 11211
```

> 透過 `version` 指令查詢時，`26.1222.1` 會顯示為 `26.12.22.1`（PHP `memcached` 則是 `26.12.22`）。這是因為 PHP `memcached` 不接受超過 255 的版號數字，兩者是同一版。

### PHP 相容性測試

兩種 extension 都有安裝時共 174 項。**測試會清空快取，請勿對正式環境執行：**
```bash
php tests/php_compat.php 127.0.0.1 11211
```

### 開發者測試

```bash
cargo test     # 自動化測試，會自動啟動 server
cargo bench    # 效能測試，會自動啟動 server
```

---

## 🐘 PHP 使用範例

`memcached` extension：
```php
$m = new Memcached();
$m->addServer('127.0.0.1', 11211);
$m->set('hello', 'world', 60);
echo $m->get('hello');
```

`memcache` extension（`memcache.protocol` 請維持預設的 `ascii`）：
```php
$m = new Memcache();
$m->connect('127.0.0.1', 11211);
$m->set('hello', 'world', 0, 60);
echo $m->get('hello');
```

存放 PHP session，修改 `php.ini`：
```ini
session.save_handler = memcached
session.save_path = "127.0.0.1:11211"
```

---

## 設定檔說明

設定檔位置為 `/etc/rdiskcached.conf`，修改後需重新啟動服務：
```bash
sudo systemctl restart rdiskcached
```

| 參數 | 範例檔的值 | 說明 |
|---|---|---|
| `use_memory` | `256` | 記憶體預算（MB），實際用量會再高一些 |
| `max_disk_mb` | `10240` | 磁碟資料量上限（MB），`0` = 不限制 |
| `bind_ip` | `"127.0.0.1"` | 綁定的 IP，請勿使用對外 IP |
| `listen_port` | `11211` | 監聽的 Port，與 Memcached 同機時請更改 |
| `threads` | `0` | 工作執行緒數量，`0` = 依 CPU 核心數 |
| `db_path` | `"/var/lib/rdiskcached/db"` | 資料目錄 |
| `log_path` | `"/var/log/rdiskcached/rdiskcached.log"` | log 檔，刪除此行則輸出到 journald |
| `debug` | `0` | `1` = 輸出 DEBUG 等級 |

**選填參數**（未設定時使用預設值）：

| 參數 | 預設值 | 說明 |
|---|---|---|
| `max_item_mb` | `2` | 單筆資料上限（MB），可設 `1`～`16`；調高前請看下方說明 |
| `sweep_interval_secs` | `60` | 每輪背景清理的間隔秒數，`0` = 停用 |
| `idle_ttl_secs` | `1800` | 多久沒存取就移出記憶體，磁碟仍保留，`0` = 停用 |
| `max_connections` | `10000` | 最大連線數，需小於 service 檔的 `LimitNOFILE` |
| `read_timeout` | `0` | 閒置幾秒後斷線；使用 PHP 持久連線請維持 `0`（不斷線） |
| `metrics_ip` | 同 `bind_ip` | Prometheus 端點的 IP |
| `metrics_port` | `9090` | Prometheus 端點的 Port，`0` = 停用 |
| `log_json` | `false` | 輸出 JSON 格式 log |
| `daemonize` | `false` | 背景執行，使用 systemd 時必須為 `false` |

**磁碟空間**：請預留 `max_disk_mb` 的 1.5 倍再加 512MB，例如上限 10GB 就準備約 16GB。

**調高 `max_item_mb`**：資料越大，寫入越慢，也越占記憶體。以 `use_memory = 256` 在 4 核心的測試機實測，2MB 寫入約 6 毫秒，16MB 約 60 毫秒；寫入 16MB 時程序記憶體最高約 775MB，請預留足夠的記憶體。

**資料過大被拒絕**：log 會記錄指令、key 的前 8 個字元與長度、資料大小（每秒最多 10 筆）。累計次數可看 Prometheus 的 `rdiskcached_store_too_large_total`，或 `stats` 的 `store_too_large`。

**log 輪替**：程式不會自動輪替 log。使用 logrotate 時請加上 `copytruncate`。
