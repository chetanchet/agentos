#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DIST="$ROOT/dist"
BIN="$ROOT/target/aarch64-unknown-linux-musl/release/agentos"

echo "=== Artifact Sizes ==="
for f in "$DIST/Image" "$BIN" "$DIST/initramfs.cpio" "$DIST/initramfs.cpio.gz" "$DIST/workspace.ext4"; do
  if [[ -f "$f" ]]; then
    bytes="$(stat -c%s "$f")"
    human="$(du -h --apparent-size "$f" | cut -f1)"
    printf "  %-42s %8s  (%d bytes)\n" "${f#"$ROOT/"}" "$human" "$bytes"
  fi
done

echo ""
echo "=== Automated QEMU Boot + Verify + Benchmark ==="
ROOT="$ROOT" python3 - <<'PY'
import json
import os
import pty
import re
import select
import signal
import socket
import subprocess
import sys
import time
import urllib.error
import urllib.request

ROOT = os.environ["ROOT"]
RUN_SH = os.path.join(ROOT, "scripts", "run.sh")
ANSI_RE = re.compile(r"\x1b\[[0-9;]*[A-Za-z]")
FATAL_MARKERS = ("Kernel panic", "Out of memory", "Oops:", "not syncing:")


def strip_ansi(text: str) -> str:
    return ANSI_RE.sub("", text)


def pick_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def stop_proc(proc: subprocess.Popen, timeout: float = 5.0) -> int:
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=timeout)
    return proc.returncode if proc.returncode is not None else -1


def parse_banner(text: str) -> dict:
    clean = strip_ansi(text)
    info = {}
    m = re.search(r"boot\s+([0-9]+(?:\.[0-9]+)?)ms", clean)
    if m:
        info["kernel_boot_ms"] = float(m.group(1))
    m = re.search(r"RAM:\s*([^\n|]+?)\s+total,\s*([^\n|]+?)\s+used,\s*([^\n|]+?)\s+free\s*\|\s*init RSS:\s*([^\n|]+?)(?:\s*\||\r?$)", clean, re.MULTILINE)
    if m:
        info["ram_total"] = m.group(1).strip()
        info["ram_used"] = m.group(2).strip()
        info["ram_free"] = m.group(3).strip()
        info["init_rss"] = m.group(4).strip()
    m = re.search(r"net:\s*([^\r\n]+)", clean)
    if m:
        info["net"] = m.group(1).strip()
    return info


def run_boot_session(
    label: str,
    mem: str = "64M",
    cpus: str = "2",
    use_gz: bool = False,
    run_checks: bool = False,
    stream: bool = False,
    boot_timeout: float = 30.0,
) -> dict:
    env = os.environ.copy()
    env["AGENTOS_MEM"] = mem
    env["AGENTOS_CPUS"] = cpus
    env["AGENTOS_USE_GZ"] = "1" if use_gz else "0"
    env["AGENTOS_RPC_PORT"] = str(pick_free_port())

    master, slave = pty.openpty()
    t_start = time.monotonic()
    proc = subprocess.Popen(
        [RUN_SH],
        stdin=slave,
        stdout=slave,
        stderr=slave,
        env=env,
        close_fds=True,
    )
    os.close(slave)

    buf = b""
    all_output = []
    result = {
        "label": label,
        "mem": mem,
        "use_gz": use_gz,
        "ok": False,
        "error": None,
        "t_prompt_ms": None,
        "exit_code": None,
        "banner": {},
        "bench": {},
        "checks": {},
    }

    def read_until(marker: str, timeout: float):
        nonlocal buf
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            r, _, _ = select.select([master], [], [], 0.05)
            if r:
                try:
                    chunk = os.read(master, 4096)
                except OSError:
                    break
                if not chunk:
                    break
                text = chunk.decode("utf-8", errors="replace")
                all_output.append(text)
                if stream:
                    sys.stdout.write(text)
                    sys.stdout.flush()
                buf += chunk
                decoded = strip_ansi(buf.decode("utf-8", errors="replace"))
                for fatal in FATAL_MARKERS:
                    if fatal in decoded:
                        return False, f"fatal kernel message: {fatal}"
                if marker.encode() in buf:
                    return True, decoded
            if proc.poll() is not None:
                return False, f"QEMU exited early with code {proc.returncode}"
        return False, f"timeout waiting for {marker!r} after {timeout:.1f}s"

    def send_cmd(cmd: str, wait_prompt: bool = True, timeout: float = 15.0) -> str:
        nonlocal buf
        buf = b""
        os.write(master, (cmd + "\n").encode())
        if not wait_prompt:
            return ""
        ok, out = read_until(" # ", timeout=timeout)
        if not ok:
            raise RuntimeError(f"command {cmd!r} failed: {out}")
        return out

    try:
        ok, boot_out = read_until(" # ", timeout=boot_timeout)
        if not ok:
            result["error"] = boot_out
            return result

        result["t_prompt_ms"] = (time.monotonic() - t_start) * 1000.0
        result["banner"] = parse_banner(boot_out)

        if run_checks:
            outputs = {}
            for cmd in [
                "uname -a",
                "free",
                "ps",
                "ip",
                "df",
                "ls /workspace",
                "echo agentos-pipe-ok | grep ok",
                "agent status",
                "agent bench",
                "agent demo",
                "cat /tmp/agent_note.txt",
            ]:
                outputs[cmd] = send_cmd(cmd)

            pipe_ok = any(
                line.strip() == "agentos-pipe-ok"
                for line in outputs["echo agentos-pipe-ok | grep ok"].splitlines()
            )
            demo_ok = "Demo complete:" in outputs["agent demo"]
            note_ok = "AgentOS autonomous tool-calling self-test: OK" in outputs["cat /tmp/agent_note.txt"]
            uname_ok = "Linux" in outputs["uname -a"] and "aarch64" in outputs["uname -a"]
            net_ok = "10.0.2.15" in outputs["ip"]

            result["checks"] = {
                "uname_aarch64": uname_ok,
                "net_eth0_ip": net_ok,
                "pipe_grep": pipe_ok,
                "agent_demo": demo_ok,
                "agent_note": note_ok,
            }

            bench_out = outputs["agent bench"]
            for key, pattern in [
                ("uptime_at_bench", r"uptime_at_bench:\s*([^\r\n]+)"),
                ("mem_total", r"mem_total:\s*([^\r\n]+)"),
                ("mem_used", r"mem_used:\s*([^\r\n]+)"),
                ("mem_available", r"mem_available:\s*([^\r\n]+)"),
                ("self_rss", r"self_rss:\s*([^\r\n]+)"),
                ("getpid_latency", r"getpid_latency:\s*([^\r\n]+)"),
                ("sh_exec_roundtrip", r"sh_exec_roundtrip:\s*([^\r\n]+)"),
                ("tool_json_rt", r"tool_json_rt:\s*([^\r\n]+)"),
            ]:
                m = re.search(pattern, bench_out)
                if m:
                    result["bench"][key] = m.group(1).strip()

            failed_checks = [k for k, v in result["checks"].items() if not v]
            if failed_checks:
                result["error"] = f"failed checks: {', '.join(failed_checks)}"
                return result

        send_cmd("poweroff", wait_prompt=False)
        try:
            proc.wait(timeout=10.0)
        except subprocess.TimeoutExpired:
            result["error"] = "timeout waiting for QEMU poweroff"
            stop_proc(proc)
            return result

        result["exit_code"] = proc.returncode
        if proc.returncode != 0:
            result["error"] = f"unexpected exit code {proc.returncode}"
            return result

        result["ok"] = True
        return result
    except Exception as exc:
        result["error"] = str(exc)
        return result
    finally:
        stop_proc(proc)
        try:
            os.close(master)
        except OSError:
            pass
        if not result["ok"] and not stream:
            tail = strip_ansi("".join(all_output))[-1000:]
            result["log_tail"] = tail


def http_json(url: str, method: str = "GET", payload=None, timeout: float = 10.0):
    data = None
    headers = {}
    if payload is not None:
        data = json.dumps(payload).encode("utf-8")
        headers["Content-Type"] = "application/json"
    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    t0 = time.monotonic()
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        raw = resp.read().decode("utf-8", errors="replace")
        dt_ms = (time.monotonic() - t0) * 1000.0
        return resp.status, json.loads(raw), dt_ms


def run_rpc_test(mem: str = "64M", cpus: str = "2") -> dict:
    port = pick_free_port()
    base = f"http://127.0.0.1:{port}"
    env = os.environ.copy()
    env["AGENTOS_MEM"] = mem
    env["AGENTOS_CPUS"] = cpus
    env["AGENTOS_USE_GZ"] = "0"
    env["AGENTOS_RPC_PORT"] = str(port)
    existing_cmdline = env.get("AGENTOS_CMDLINE", "").strip()
    env["AGENTOS_CMDLINE"] = (existing_cmdline + " agentos.mode=serve").strip()

    t_start = time.monotonic()
    proc = subprocess.Popen(
        [RUN_SH],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        env=env,
        close_fds=True,
    )

    result = {
        "ok": False,
        "port": port,
        "ready_ms": None,
        "checks": {},
        "latencies_ms": {},
        "info": None,
        "error": None,
    }

    try:
        # Poll GET /health until daemon is ready
        deadline = time.monotonic() + 30.0
        ready = False
        while time.monotonic() < deadline:
            if proc.poll() is not None:
                raise RuntimeError(f"QEMU exited early with code {proc.returncode}")
            try:
                status, body, _ = http_json(f"{base}/health", timeout=1.0)
                if status == 200 and body.get("status") == "ok":
                    ready = True
                    result["ready_ms"] = (time.monotonic() - t_start) * 1000.0
                    break
            except (urllib.error.URLError, OSError, json.JSONDecodeError):
                time.sleep(0.05)
        if not ready:
            raise RuntimeError("timed out waiting for GET /health")

        # 1. GET /health latency (5 samples)
        health_lats = []
        for _ in range(5):
            st, body, dt = http_json(f"{base}/health")
            assert st == 200 and body.get("status") == "ok", f"/health unexpected: {st} {body}"
            health_lats.append(dt)
        result["checks"]["GET /health"] = True
        result["latencies_ms"]["health_avg"] = sum(health_lats) / len(health_lats)
        result["latencies_ms"]["health_min"] = min(health_lats)
        result["latencies_ms"]["health_max"] = max(health_lats)

        # 2. GET /info
        st, info, dt = http_json(f"{base}/info")
        assert st == 200 and "mem_total_kib" in info and "kernel" in info, f"/info unexpected: {st} {info}"
        result["checks"]["GET /info"] = True
        result["latencies_ms"]["info"] = dt
        result["info"] = info

        # 3. POST /fs/write
        test_path = "/tmp/rpc_test.txt"
        test_content = "hello-from-host-rpc\n"
        st, wr, dt = http_json(
            f"{base}/fs/write",
            method="POST",
            payload={"path": test_path, "content": test_content},
        )
        assert st == 200 and wr.get("bytes") == len(test_content), f"/fs/write unexpected: {st} {wr}"
        result["checks"]["POST /fs/write"] = True
        result["latencies_ms"]["fs_write"] = dt

        # 4. POST /fs/read
        st, rd, dt = http_json(
            f"{base}/fs/read",
            method="POST",
            payload={"path": test_path},
        )
        assert st == 200 and rd.get("content") == test_content, f"/fs/read unexpected: {st} {rd}"
        result["checks"]["POST /fs/read"] = True
        result["latencies_ms"]["fs_read"] = dt

        # 5. POST /exec
        st, ex, dt = http_json(
            f"{base}/exec",
            method="POST",
            payload={"command": f"cat {test_path} | wc -c"},
        )
        tokens = ex.get("stdout", "").strip().split()
        assert st == 200 and ex.get("exit_code") == 0 and tokens and tokens[-1] == str(len(test_content)), (
            f"/exec unexpected: {st} {ex}"
        )
        result["checks"]["POST /exec"] = True
        result["latencies_ms"]["exec"] = dt

        # Verify pipeline inside /exec
        st, ex2, _ = http_json(
            f"{base}/exec",
            method="POST",
            payload={"command": "echo rpc-pipe-ok | grep ok"},
        )
        assert st == 200 and ex2.get("exit_code") == 0 and "rpc-pipe-ok" in ex2.get("stdout", ""), (
            f"/exec pipe unexpected: {st} {ex2}"
        )
        result["checks"]["POST /exec (pipe)"] = True

        result["ok"] = True
        return result
    except Exception as exc:
        result["error"] = str(exc)
        return result
    finally:
        stop_proc(proc)
        if proc.stdout is not None:
            out = proc.stdout.read().decode("utf-8", errors="replace")
            if not result["ok"]:
                result["log_tail"] = strip_ansi(out)[-1200:]


# Run main 64M uncompressed boot + full checks
main_res = run_boot_session("64M uncompressed", mem="64M", use_gz=False, run_checks=True, stream=True)
if not main_res["ok"]:
    print(f"\nERROR in main boot test: {main_res['error']}", file=sys.stderr)
    sys.exit(1)

print("\n=== Uncompressed vs Gzip Initramfs Boot Comparison (64M, 2 CPU) ===")
gz_res = run_boot_session("64M gzip", mem="64M", use_gz=True, run_checks=False, stream=False)
for r in (main_res, gz_res):
    if r["ok"]:
        kb = r["banner"].get("kernel_boot_ms")
        kb_s = f"{kb:.0f} ms" if kb is not None else "n/a"
        print(f"  {r['label']:<20} wall->prompt: {r['t_prompt_ms']:>7.0f} ms | kernel boot: {kb_s:>8} | init RSS: {r['banner'].get('init_rss', 'n/a')}")
    else:
        print(f"  {r['label']:<20} FAILED: {r['error']}")

print("\n=== Minimal Boot RAM Probe (uncompressed, 2 CPU) ===")
ram_results = []
min_working_ram = "64M"
for mem in ("32M", "48M"):
    r = run_boot_session(f"{mem} uncompressed", mem=mem, use_gz=False, run_checks=False, stream=False)
    ram_results.append(r)
    if r["ok"]:
        print(f"  {mem:<6} OK   wall->prompt: {r['t_prompt_ms']:>7.0f} ms | RAM used: {r['banner'].get('ram_used', 'n/a')} | free: {r['banner'].get('ram_free', 'n/a')}")
        min_working_ram = mem
        if mem == "32M":
            break
    else:
        print(f"  {mem:<6} FAIL ({r['error']})")
        if r.get("log_tail"):
            last_line = r["log_tail"].strip().splitlines()[-1] if r["log_tail"].strip() else ""
            if last_line:
                print(f"         last log: {last_line}")

print("\n=== RPC Daemon Test (agentos.mode=serve via hostfwd) ===")
rpc_res = run_rpc_test(mem="64M", cpus="2")
if rpc_res["ok"]:
    print(f"  Boot -> GET /health ready: {rpc_res['ready_ms']:.0f} ms (port {rpc_res['port']})")
    for k, ok in rpc_res["checks"].items():
        print(f"  {k:<20} {'OK' if ok else 'FAIL'}")
    lats = rpc_res["latencies_ms"]
    print(f"  Latencies: /health avg={lats['health_avg']:.2f}ms (min={lats['health_min']:.2f}, max={lats['health_max']:.2f}), "
          f"/info={lats['info']:.2f}ms, /fs/write={lats['fs_write']:.2f}ms, "
          f"/fs/read={lats['fs_read']:.2f}ms, /exec={lats['exec']:.2f}ms")
    info = rpc_res["info"]
    print(f"  /info snapshot: os={info.get('os')}, kernel={info.get('kernel')}, "
          f"mem_total={info.get('mem_total_kib')} KiB, mem_used={info.get('mem_used_kib')} KiB, "
          f"rss={info.get('self_rss_kib')} KiB, procs={info.get('process_count')}")
else:
    print(f"  RPC TEST FAILED: {rpc_res['error']}")
    if rpc_res.get("log_tail"):
        print("  --- serial log tail ---")
        print(rpc_res["log_tail"])

print("\n=== Summary ===")
print(f"  Main 64M uncompressed: {'PASS' if main_res['ok'] else 'FAIL'} (wall->prompt {main_res['t_prompt_ms']:.0f} ms, exit {main_res['exit_code']})")
print(f"  Main 64M gzip:         {'PASS' if gz_res['ok'] else 'FAIL'}" + (f" (wall->prompt {gz_res['t_prompt_ms']:.0f} ms)" if gz_res['ok'] else f" ({gz_res['error']})"))
print(f"  Min working RAM:       {min_working_ram}")
print(f"  RPC daemon tests:      {'PASS' if rpc_res['ok'] else 'FAIL'}")
if main_res["bench"]:
    b = main_res["bench"]
    print(f"  In-guest bench:        getpid={b.get('getpid_latency', 'n/a')}, sh_exec={b.get('sh_exec_roundtrip', 'n/a')}, "
          f"tool_json={b.get('tool_json_rt', 'n/a')}, self_rss={b.get('self_rss', 'n/a')}")

if not (main_res["ok"] and gz_res["ok"] and rpc_res["ok"]):
    sys.exit(1)
PY
