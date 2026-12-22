<?php
/**
 * PHP memcache / memcached extension 相容性測試
 * 用法: php php_compat.php [host] [port]
 * 注意: 會執行 flush，請勿對正式環境的快取執行。
 */
error_reporting(E_ALL & ~E_DEPRECATED);
$host = $argv[1] ?? '127.0.0.1';
$port = (int)($argv[2] ?? 11211);
$pass = 0; $fail = 0;

function check(string $name, bool $ok, $got = null): void {
    global $pass, $fail;
    if ($ok) { $pass++; return; }
    $fail++;
    echo "  FAIL  $name", $got === null ? '' : '  got=' . substr(var_export($got, true), 0, 120), "\n";
}

function common_values(): array {
    return [
        'str' => 'hello', 'empty' => '', 'int' => 12345, 'float' => 1.5,
        'true' => true, 'false' => false, 'array' => ['a' => 1, 'b' => [1, 2, 3]],
        'utf8' => '繁體中文測試', 'crlf' => "a\r\nEND\r\nget x\r\n", 'bin' => random_bytes(5000),
        'big' => str_repeat('0123456789abcdef', 40000),
    ];
}

function test_memcached(string $host, int $port, bool $binary): void {
    $t = $binary ? 'memcached/binary' : 'memcached/text';
    echo "== $t\n";
    $m = new Memcached();
    $m->setOptions([
        Memcached::OPT_BINARY_PROTOCOL => $binary,
        Memcached::OPT_COMPRESSION => false,
        Memcached::OPT_TCP_NODELAY => true,
        Memcached::OPT_CONNECT_TIMEOUT => 1000,
        Memcached::OPT_RECV_TIMEOUT => 2000000,
        Memcached::OPT_POLL_TIMEOUT => 2000,
    ]);
    $m->addServer($host, $port);
    check("$t flush", $m->flush());
    check("$t getVersion", is_array($m->getVersion()) && !in_array('255.255.255', $m->getVersion()), $m->getVersion());

    foreach (common_values() as $k => $v) {
        check("$t set $k", $m->set("v_$k", $v, 60), $m->getResultMessage());
        $g = $m->get("v_$k");
        check("$t get $k", $g === $v && $m->getResultCode() === Memcached::RES_SUCCESS, $g);
    }
    check("$t miss", $m->get('nope') === false && $m->getResultCode() === Memcached::RES_NOTFOUND, $m->getResultMessage());

    $long = str_repeat('k', 240);
    $m->set($long, 'long', 60);
    check("$t 240-byte key", $m->get($long) === 'long', $m->getResultMessage());

    $items = [];
    for ($i = 0; $i < 1000; $i++) $items["multi_$i"] = "value $i";
    check("$t setMulti 1000", $m->setMulti($items, 60), $m->getResultMessage());
    $g = $m->getMulti(array_keys($items));
    check("$t getMulti 1000", $g == $items, is_array($g) ? count($g) : $g);
    $g = $m->getMulti(array_merge(array_keys($items), ['missing1', 'missing2']), Memcached::GET_PRESERVE_ORDER);
    check("$t getMulti preserve order", is_array($g) && count($g) === 1002 && $g['missing1'] === null);
    $m->getDelayed(['multi_1', 'multi_2'], true);
    $d = $m->fetchAll();
    check("$t getDelayed+cas", is_array($d) && count($d) === 2 && !empty($d[0]['cas']), $d);
    $d = $m->deleteMulti(['multi_1', 'multi_2']);
    check("$t deleteMulti", $d === ['multi_1' => true, 'multi_2' => true], $d);

    check("$t add new", $m->add('a1', 'x', 60));
    check("$t add existing", $m->add('a1', 'y', 60) === false && $m->get('a1') === 'x');
    check("$t replace existing", $m->replace('a1', 'z', 60) && $m->get('a1') === 'z');
    check("$t replace missing", $m->replace('a2', 'z', 60) === false);
    check("$t append", $m->append('a1', 'AA') && $m->get('a1') === 'zAA', $m->get('a1'));
    check("$t prepend", $m->prepend('a1', 'BB') && $m->get('a1') === 'BBzAA', $m->get('a1'));
    check("$t append missing", !$m->append('a2', 'AA'));

    $m->set('c1', 'v1', 60);
    $e = $m->get('c1', null, Memcached::GET_EXTENDED);
    check("$t gets token", is_array($e) && !empty($e['cas']), $e);
    if (is_array($e) && !empty($e['cas'])) {
        check("$t cas ok", $m->cas($e['cas'], 'c1', 'v2', 60), $m->getResultMessage());
        check("$t cas stale", $m->cas($e['cas'], 'c1', 'v3', 60) === false
            && $m->getResultCode() === Memcached::RES_DATA_EXISTS, $m->getResultMessage());
        check("$t cas value kept", $m->get('c1') === 'v2', $m->get('c1'));
    }

    $m->set('n', 10, 60);
    check("$t increment", $m->increment('n', 5) === 15);
    check("$t decrement", $m->decrement('n', 3) === 12);
    check("$t decrement floor", $m->decrement('n', 100) === 0);
    check("$t get int back", $m->get('n') === 0, $m->get('n'));
    check("$t increment missing", $m->increment('n_missing') === false);
    if ($binary) {
        check("$t increment initial", $m->increment('n_init', 1, 100, 60) === 100, $m->getResultMessage());
        check("$t increment initial 2nd", $m->increment('n_init', 1, 100, 60) === 101);
    }
    $m->set('text', 'abc', 60);
    check("$t increment non-numeric", @$m->increment('text') === false);
    check("$t non-numeric kept", $m->get('text') === 'abc', $m->get('text'));

    $m->set('t1', 'x', 1);
    check("$t touch", $m->touch('t1', 60), $m->getResultMessage());
    check("$t touch missing", $m->touch('t_missing', 60) === false);
    $m->set('t2', 'x', 1);
    $m->set('t3', 'x', time() + 3600);
    $m->set('t4', 'x', time() - 10);
    check("$t absolute ttl", $m->get('t3') === 'x');
    check("$t past ttl", $m->get('t4') === false);
    usleep(2200000);
    check("$t touched survives", $m->get('t1') === 'x');
    check("$t expired", $m->get('t2') === false);

    check("$t delete", $m->delete('a1'));
    check("$t delete missing", $m->delete('a1') === false && $m->getResultCode() === Memcached::RES_NOTFOUND, $m->getResultMessage());

    check("$t too large", @$m->set('huge', str_repeat('x', 3 * 1024 * 1024), 60) === false);
    $m->set('after', 'ok', 60);
    check("$t usable after too large", $m->get('after') === 'ok', $m->getResultMessage());

    // noreply：之後的回應不可錯位
    $n = new Memcached();
    $n->setOptions([Memcached::OPT_BINARY_PROTOCOL => $binary, Memcached::OPT_NOREPLY => true, Memcached::OPT_RECV_TIMEOUT => 2000000]);
    $n->addServer($host, $port);
    for ($i = 0; $i < 50; $i++) $n->set("nr_$i", "nr$i", 60);
    $n->setOption(Memcached::OPT_NOREPLY, false);
    $ok = true;
    for ($i = 0; $i < 50; $i++) $ok = $ok && $n->get("nr_$i") === "nr$i";
    check("$t noreply stays in sync", $ok);

    // 壓縮
    $m->setOption(Memcached::OPT_COMPRESSION, true);
    $z = str_repeat('compress me ', 5000);
    $m->set('z', $z, 60);
    check("$t compression", $m->get('z') === $z);

    $s = $m->getStats();
    $s = is_array($s) ? reset($s) : null;
    check("$t getStats", is_array($s) && $s['curr_items'] > 0 && isset($s['get_hits'], $s['uptime']), $s);
    check("$t flush at end", $m->flush() && $m->get('after') === false);
}

function test_memcache(string $host, int $port): void {
    $t = 'memcache';
    echo "== $t\n";
    $m = new Memcache();
    if (!@$m->connect($host, $port, 2)) { check("$t connect", false); return; }
    check("$t flush", $m->flush());
    check("$t getVersion", is_string($m->getVersion()), $m->getVersion());
    foreach (common_values() as $k => $v) {
        check("$t set $k", $m->set("v_$k", $v, 0, 60));
        $g = $m->get("v_$k");
        check("$t get $k", $g === $v, $g);
    }
    check("$t miss", $m->get('nope') === false);
    $keys = $want = [];
    for ($i = 0; $i < 500; $i++) { $keys[] = "mm_$i"; $want["mm_$i"] = "v$i"; $m->set("mm_$i", "v$i", 0, 60); }
    $g = $m->get($keys);
    check("$t get array of 500", $g == $want, is_array($g) ? count($g) : $g);
    $long = str_repeat('k', 240);
    $m->set($long, 'long', 0, 60);
    check("$t 240-byte key", $m->get($long) === 'long');
    $z = str_repeat('compress me ', 5000);
    check("$t compressed", $m->set('z', $z, MEMCACHE_COMPRESSED, 60) && $m->get('z') === $z);
    check("$t add new", $m->add('a1', 'x', 0, 60));
    check("$t add existing", !$m->add('a1', 'y', 0, 60));
    check("$t replace", $m->replace('a1', 'z', 0, 60) && $m->get('a1') === 'z');
    check("$t replace missing", !$m->replace('a2', 'z', 0, 60));
    $m->set('n', 10, 0, 60);
    check("$t increment", $m->increment('n', 5) === 15);
    check("$t decrement", $m->decrement('n', 3) === 12);
    check("$t increment missing", !$m->increment('n_missing'));
    if (method_exists($m, 'cas')) {
        $flags = $cas = null;
        $m->set('c1', 'v1', 0, 60);
        $m->get('c1', $flags, $cas);
        check("$t gets token", !empty($cas), $cas);
        check("$t cas ok", $m->cas('c1', 'v2', 0, 60, $cas));
        check("$t cas stale", !$m->cas('c1', 'v3', 0, 60, $cas) && $m->get('c1') === 'v2', $m->get('c1'));
        check("$t append", $m->append('c1', 'X') && $m->get('c1') === 'v2X', $m->get('c1'));
    }
    check("$t delete", $m->delete('a1'));
    check("$t delete missing", !$m->delete('a1'));
    $s = $m->getStats();
    check("$t getStats", is_array($s) && isset($s['curr_items'], $s['get_hits']), $s);
    check("$t getExtendedStats", is_array($m->getExtendedStats()));
    check("$t flush at end", $m->flush() && $m->get('c1') === false);
    $m->close();
}

function test_session(string $host, int $port, string $handler): void {
    echo "== session/$handler\n";
    $path = $handler === 'memcached' ? "$host:$port" : "tcp://$host:$port";
    $run = function (string $body) use ($handler, $path) {
        $code = "session_id('phpcompat123'); session_start(); $body session_write_close();";
        return shell_exec(PHP_BINARY . ' -d session.use_strict_mode=0 -d session.save_handler=' . $handler
            . ' -d session.save_path=' . escapeshellarg($path) . ' -r ' . escapeshellarg($code) . ' 2>&1');
    };
    $run('$_SESSION["user"]="ryan"; $_SESSION["n"]=1;');
    $run('$_SESSION["n"]++;');
    $out = $run('echo $_SESSION["user"] ?? "?", ":", $_SESSION["n"] ?? "?";');
    check("session/$handler round trip", $out === 'ryan:2', $out);
}

if (extension_loaded('memcached')) {
    test_memcached($host, $port, false);
    test_memcached($host, $port, true);
    test_session($host, $port, 'memcached');
} else echo "-- 略過 memcached（未安裝）\n";
if (extension_loaded('memcache')) {
    test_memcache($host, $port);
    test_session($host, $port, 'memcache');
} else echo "-- 略過 memcache（未安裝）\n";
echo "\npass=$pass fail=$fail\n";
exit($fail ? 1 : 0);
