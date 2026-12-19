# AgentOS

A minimal, fast-booting, terminal-only Linux OS designed for autonomous AI agents on `aarch64` (`QEMU virt`).
All userspace components—`init`, POSIX-like shell, Unix coreutils, networking/TLS client, AI agent loop, and HTTP/JSON RPC daemon—are compiled into a single 100% static `aarch64-unknown-linux-musl` Rust binary (`/init`) with multicall symlinks.

## Architecture

- **Kernel**: Custom minimal `arm64` Linux Image built from `allnoconfig` + [kernel/agentos.config](kernel/agentos.config) with zero loadable modules. Includes `virtio-mmio`, `PL011` serial console, `virtio-net`, `virtio-blk` (`ext4` workspace), `virtio-rng`, uncompressed + gzip initramfs, and PSCI poweroff.
- **Multicall Userspace (`/init`)**: Single static Rust binary symlinked into `/bin/*` and `/sbin/*` to avoid duplicating `std`, `rustls`, `ring`, or `serde`.
  - **PID 1 (`agent-init`)**: Mounts `/proc`, `/sys`, `/dev`, `/dev/pts`, `/tmp`, `/run`, and optional `/workspace` (`/dev/vda` ext4); configures `lo` and `eth0` (instant static QEMU SLIRP defaults or opt-in DHCP); forwards `agentos.*` kernel cmdline parameters to environment variables; supports headless `agentos.cmd` and `agentos.mode=serve`; supervises the interactive shell.
  - **Shell & Coreutils (`agent-shell`)**: In-process builtins (`echo`, `pwd`, `env`, `cat`, `ls`, `mkdir`, `rm`, `cp`, `mv`, `touch`, `stat`, `head`, `tail`, `wc`, `grep`, `find`, `tee`, `chmod`, `ps`, `free`, `df`, `uname`, `uptime`, `id`, `hostname`, `date`, `ip`, `dmesg`, `clear`, `sleep`, `kill`, `which`, `true`, `false`, `fetch`, `sync`, `help`), pipelines, and redirection.
  - **AI Runtime (`agent-runtime`)**: ReAct tool-calling loop with 5 built-in tools (`shell`, `read_file`, `write_file`, `list_dir`, `sys_info`), optional resource limits (`RLIMIT_AS`, `RLIMIT_CPU`), and a single-threaded HTTP/1.1 JSON control daemon (`agent serve`).
  - **System & Network Primitives (`agent-common`)**: Raw Linux syscalls/ioctls, DHCP client, and HTTP/HTTPS client backed by `rustls` + `ring` + `webpki-roots`.

## Directory Layout

```text
agentos/
├── Cargo.toml                  # Rust workspace (release profile: opt-level="z", LTO, strip)
├── .cargo/config.toml          # Cross-compile/musl target settings
├── crates/
│   ├── agentos/                # Multicall binary entrypoint (dispatches on argv[0])
│   ├── agent-init/             # PID 1 init, mounts, network setup, cmdline parsing, shell supervisor
│   ├── agent-shell/            # Interactive shell, pipelines, and built-in coreutils
│   ├── agent-runtime/          # ReAct agent loop, LLM providers, tools, and HTTP RPC daemon
│   └── agent-common/           # Syscall/ioctl wrappers, DHCP client, HTTP/TLS client
├── kernel/
│   └── agentos.config          # Minimal arm64 kernel config fragment
├── scripts/
│   ├── build-kernel.sh         # Downloads & compiles dist/Image
│   ├── build-os.sh             # Builds static agentos binary, initramfs, and sparse workspace.ext4
│   ├── run.sh                  # Launches AgentOS in QEMU virt
│   └── bench.sh                # Artifact sizes, boot verify, gzip/RAM comparison, and RPC tests
└── dist/                       # Built artifacts (Image, initramfs.cpio, initramfs.cpio.gz, workspace.ext4)
```

## Build, Run, and Benchmark

```bash
# 1. Build minimal arm64 kernel Image
./scripts/build-kernel.sh

# 2. Build static Rust binary, initramfs (raw + gzip), and sparse 64 MiB workspace.ext4
./scripts/build-os.sh

# 3. Boot interactive shell in QEMU (default: 64M RAM, 2 vCPUs, hostfwd 127.0.0.1:8080 -> :8080)
./scripts/run.sh

# 4. Run full end-to-end verification, boot/RAM comparison, and RPC daemon benchmark
./scripts/bench.sh
```

Useful `run.sh` environment variables:

| Variable | Default | Description |
| --- | --- | --- |
| `AGENTOS_MEM` | `64M` | Guest RAM size |
| `AGENTOS_CPUS` | `2` | Guest vCPU count |
| `AGENTOS_USE_GZ` | `0` | Set to `1` to boot `dist/initramfs.cpio.gz` |
| `AGENTOS_RPC_PORT` | `8080` | Host port forwarded to guest TCP `:8080` |
| `AGENTOS_CMDLINE` | _(empty)_ | Extra kernel command-line parameters |
| `AGENT_PROVIDER` | _(unset)_ | Forwarded to `agentos.provider` |
| `AGENT_API_URL` | _(unset)_ | Forwarded to `agentos.api_url` |
| `AGENT_API_KEY` | _(unset)_ | Forwarded to `agentos.api_key` |
| `AGENT_MODEL` | _(unset)_ | Forwarded to `agentos.model` |
| `AGENT_MAX_STEPS` | _(unset)_ | Forwarded to `agentos.max_steps` |

## Kernel Command-Line Options

| Option | Default | Description |
| --- | --- | --- |
| `agentos.ip=<cidr>` | `10.0.2.15/24` | Static IPv4 address for `eth0` |
| `agentos.gw=<ip>` | `10.0.2.2` | Default IPv4 gateway |
| `agentos.dns=<ip>` | `10.0.2.3`, `1.1.1.1` | DNS server written to `/etc/resolv.conf` |
| `agentos.dhcp=1` | off | Acquire IPv4 lease via DHCP on `eth0` |
| `agentos.provider=<name>` | `openai` | Sets `AGENT_PROVIDER` (`openai`, `ollama`, `anthropic`, `mock`) |
| `agentos.api_url=<url>` | provider default | Sets `AGENT_API_URL` |
| `agentos.api_key=<key>` | _(empty)_ | Sets `AGENT_API_KEY` |
| `agentos.model=<name>` | provider default | Sets `AGENT_MODEL` |
| `agentos.max_steps=<n>` | `10` | Sets `AGENT_MAX_STEPS` |
| `agentos.cmd=<shell cmd>` | _(none)_ | Execute a command before starting the shell |
| `agentos.poweroff=1` | off | Power off automatically after `agentos.cmd` finishes |
| `agentos.mode=serve` | _(none)_ | Start the HTTP/JSON RPC daemon directly from PID 1 |
| `agentos.bind=<addr:port>` | `0.0.0.0:8080` | Bind address when `agentos.mode=serve` |

## AI Agent Usage

Inside AgentOS, use `agent`:

```sh
agent status                                        # OS footprint, network, and LLM config
agent bench                                         # In-guest syscall, exec, and JSON latency
agent demo                                          # Offline self-test of the ReAct tool loop
agent run [--max-steps N] [--max-mem-mb M] [--max-cpu-s S] <prompt>
agent serve [addr:port]                             # Start HTTP/JSON control daemon (default 0.0.0.0:8080)
```

Provider configuration via environment variables (or `agentos.*` kernel cmdline):

- **OpenAI**:
  ```bash
  AGENT_PROVIDER=openai AGENT_API_KEY=sk-... AGENT_MODEL=gpt-4o-mini ./scripts/run.sh
  ```
- **Ollama / vLLM / Local OpenAI-compatible** (e.g., running on host at `10.0.2.2:11434`):
  ```bash
  AGENT_PROVIDER=ollama AGENT_API_URL=http://10.0.2.2:11434/v1/chat/completions AGENT_MODEL=llama3.2 ./scripts/run.sh
  ```
- **Anthropic**:
  ```bash
  AGENT_PROVIDER=anthropic AGENT_API_KEY=sk-ant-... AGENT_MODEL=claude-sonnet-4-20250514 ./scripts/run.sh
  ```
- **Mock (offline)**:
  ```bash
  AGENT_PROVIDER=mock ./scripts/run.sh
  # or run `agent demo` directly inside the guest
  ```

## RPC Daemon API

Start inside the guest with `agent serve 0.0.0.0:8080`, or boot headless from the host:

```bash
AGENTOS_CMDLINE="agentos.mode=serve" AGENTOS_RPC_PORT=8080 ./scripts/run.sh
```

Endpoints (JSON request/response over HTTP/1.1):

| Method & Path | Request Body | Response (`200 OK`) |
| --- | --- | --- |
| `GET /health` | — | `{"status": "ok"}` |
| `GET /info` | — | `os`, `kernel`, `uptime_secs`, `cpus`, `mem_total_kib`, `mem_used_kib`, `mem_available_kib`, `self_rss_kib`, `process_count` |
| `POST /exec` | `{"command": "...", "timeout_secs": 30, "workdir": "..."}` | `{"exit_code": 0, "stdout": "...", "stderr": "..."}` |
| `POST /fs/read` | `{"path": "/tmp/file"}` | `{"path": "/tmp/file", "content": "..."}` |
| `POST /fs/write` | `{"path": "/tmp/file", "content": "..."}` | `{"path": "/tmp/file", "bytes": 12}` |
| `POST /agent/run` | `{"prompt": "...", "max_steps": 8}` | `{"answer": "..."}` |

## Benchmarks

Measured on `QEMU emulator 10.0.13` (`-M virt -cpu cortex-a53 -smp 2`, TCG software emulation) via `./scripts/bench.sh`:

### Artifact Sizes

| Artifact | Size | Exact Bytes |
| --- | --- | --- |
| `dist/Image` (Linux `6.12.123` aarch64, zero modules) | 4.8 MiB | `5,027,848` |
| `target/aarch64-unknown-linux-musl/release/agentos` (static musl) | 1.5 MiB | `1,511,752` |
| `dist/initramfs.cpio` (uncompressed) | 1.5 MiB | `1,520,128` |
| `dist/initramfs.cpio.gz` (gzip -9) | 868 KiB | `888,455` |
| `dist/workspace.ext4` (sparse ext4 workspace) | 64 MiB | `67,108,864` |

### Boot Time & Memory Footprint

| Configuration | Wall → Prompt | Kernel Boot | RAM Used / Available | `init` RSS |
| --- | --- | --- | --- | --- |
| `64M`, uncompressed `initramfs.cpio` | `1218 ms` | `810 ms` | `11.1 MiB` / `43.6 MiB` (of `55.9 MiB`) | `976 KiB` |
| `64M`, gzip `initramfs.cpio.gz` | `1179 ms` | `780 ms` | — | `976 KiB` |
| `32M`, uncompressed `initramfs.cpio` | `1172 ms` | — | `9.3 MiB` / `13.9 MiB` free | `976 KiB` |

Minimum tested working RAM: **`32M`** (boots cleanly to interactive shell and powers off with exit code `0`).

### In-Guest Microbenchmarks (`agent bench`, 64M)

| Metric | Value |
| --- | --- |
| `self_rss` | `908 KiB` |
| `getpid_latency` | `2636 ns/op` |
| `sh_exec_roundtrip` | `22.44 ms` (exit `0`) |
| `tool_json_rt` | `2452 us/op` |

### Host → Guest RPC Daemon (`agentos.mode=serve`, QEMU `hostfwd`, 64M)

- **Boot → `GET /health` ready**: `1279 ms`
- **Daemon RSS**: `924 KiB` (`41` processes)
- **Round-trip latencies**:
  - `GET /health`: avg `23.12 ms` (min `10.92 ms`, max `54.66 ms`)
  - `GET /info`: `120.23 ms`
  - `POST /fs/write`: `17.20 ms`
  - `POST /fs/read`: `12.27 ms`
  - `POST /exec`: `71.88 ms` (`POST /exec` pipeline also verified)

All verification checks pass cleanly (`uname -a`, `free`, `ps`, `ip`, `df`, `/workspace` ext4 mount, interactive pipes, `agent status`, `agent bench`, `agent demo`, `/tmp/agent_note.txt`, gzip boot, `32M` minimal RAM boot, RPC daemon endpoints, and PSCI `poweroff` exit code `0`).
