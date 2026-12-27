#!/usr/bin/env python3
"""Virtual Full-SBS display helper for glasses-free stereoscopic dev and capture loops (#568).

Provides zero-root virtual Full-SBS (default 3840x1080 @ 60 Hz) output and a staged DRM sysfs
override directory (`FLAT3D_DRM_DIR`) backed by the captured Xreal One Pro 3D EDID so
`flat3d-inject status`, `flat3d-run`, `flat3d-app`, Proton/DXGI hooks, and `flat3d-inject xray`
can be tested without plugging in physical glasses.

Two zero-root display backends are supported:
- `kwin` (Desktop Mode default): starts `krdpserver --virtual-monitor <W>x<H>@<scale> --plasma`
  bound strictly to `127.0.0.1` with an ephemeral self-signed TLS certificate and random
  per-session password, paired with an invisible headless `SDL_VIDEODRIVER=dummy sdl-freerdp3`
  loopback client. KWin creates a real `Virtual-<W>x<H>@<scale>` Wayland/XWayland output visible
  to `kscreen-doctor`, `xrandr`, `xdotool`, `spectacle`, and Steam/Proton.
- `gamescope` (isolated / Game Mode parity): launches commands inside
  `ENABLE_GAMESCOPE_WSI=0 gamescope --backend headless -w <W> -h <H> -W <W> -H <H> -r <Hz>
  --force-windows-fullscreen -- <cmd...>` (or `--backend wayland` when `--windowed` is passed),
  avoiding KDE XWayland fractional scaling and exposing a native `<W>x<H>` PipeWire video node.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import secrets
import shlex
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parents[1]
DEFAULT_EDID_HEX = REPO_ROOT / "docs/notes/evidence/2026-12-06-glasses/3d-mode.edid.hex"
DEFAULT_RES = "3840x1080"
DEFAULT_HZ = 60
DEFAULT_SCALE = "1"
DEFAULT_CONNECTOR = "card0-DP-1"
EDID_BLOCK_LEN = 128
ANSI_RE = re.compile(r"\x1b\[[0-9;]*m")


@dataclass(frozen=True)
class DisplayMode:
    width: int
    height: int
    hz: int

    @property
    def res_str(self) -> str:
        return f"{self.width}x{self.height}"

    @property
    def label(self) -> str:
        return f"{self.width}x{self.height}@{self.hz}"


@dataclass(frozen=True)
class KScreenOutput:
    name: str
    enabled: bool
    connected: bool
    priority: int | None
    x: int
    y: int
    width: int
    height: int
    scale: float


def default_state_dir() -> Path:
    runtime = os.environ.get("XDG_RUNTIME_DIR")
    if runtime:
        return Path(runtime) / "flat3d-virtual-sbs"
    return Path(tempfile.gettempdir()) / f"flat3d-virtual-sbs-{os.getuid()}"


def parse_mode(res: str, hz: int | None = None) -> DisplayMode:
    """Parse `WxH` or `WxH@Hz` (with optional `--hz` override) into a validated DisplayMode."""
    raw = res.strip()
    inline_hz: int | None = None
    if "@" in raw:
        res_part, hz_part = raw.split("@", 1)
        try:
            inline_hz = int(hz_part.strip())
        except ValueError as exc:
            raise ValueError(f"invalid refresh rate in `{res}`") from exc
    else:
        res_part = raw
    m = re.fullmatch(r"(\d+)x(\d+)", res_part.strip())
    if not m:
        raise ValueError(f"invalid resolution `{res}` (expected WxH or WxH@Hz)")
    width, height = int(m.group(1)), int(m.group(2))
    chosen_hz = hz if hz is not None else (inline_hz if inline_hz is not None else DEFAULT_HZ)
    if width < 320 or height < 200 or width > 8192 or height > 4320:
        raise ValueError(f"resolution out of range: {width}x{height}")
    if chosen_hz < 24 or chosen_hz > 240:
        raise ValueError(f"refresh rate out of range: {chosen_hz} Hz")
    return DisplayMode(width=width, height=height, hz=chosen_hz)


def load_edid_hex(path: Path) -> bytearray:
    """Decode a hex-encoded 128-byte VESA base EDID block."""
    raw_hex = re.sub(r"\s+", "", path.read_text(encoding="utf-8"))
    data = bytearray(bytes.fromhex(raw_hex))
    if len(data) < EDID_BLOCK_LEN:
        raise ValueError(f"{path}: EDID shorter than {EDID_BLOCK_LEN} bytes ({len(data)})")
    if bytes(data[:8]) != b"\x00\xff\xff\xff\xff\xff\xff\x00":
        raise ValueError(f"{path}: invalid VESA EDID header")
    return data[:EDID_BLOCK_LEN]


def build_edid_for_mode(base_edid: bytes, mode: DisplayMode) -> bytes:
    """Return a valid 128-byte VESA EDID matching `mode` (preserves captured bytes for 3840x1080@60)."""
    if len(base_edid) < EDID_BLOCK_LEN:
        raise ValueError(f"base EDID shorter than {EDID_BLOCK_LEN} bytes")
    block = bytearray(base_edid[:EDID_BLOCK_LEN])
    if mode.width == 3840 and mode.height == 1080 and mode.hz == 60:
        if sum(block) % 256 != 0:
            block[127] = (256 - (sum(block[:127]) % 256)) % 256
        return bytes(block)

    # Patch Detailed Timing Descriptor #1 (bytes 54..72) for custom WxH@Hz.
    # Base EDID DTD encodes width/height/blanking in 12-bit fields (max 4095).
    if mode.width > 4095 or mode.height > 4095:
        # Leave base timing intact when exceeding 12-bit base-EDID DTD range; `modes` carries WxH.
        block[127] = (256 - (sum(block[:127]) % 256)) % 256
        return bytes(block)

    h_blank = 160
    v_blank = 45
    h_total = mode.width + h_blank
    v_total = mode.height + v_blank
    pixel_clock_10khz = max(1, min(0xFFFF, round((h_total * v_total * mode.hz) / 10_000)))

    d = bytearray(block[54:72])
    d[0] = pixel_clock_10khz & 0xFF
    d[1] = (pixel_clock_10khz >> 8) & 0xFF
    d[2] = mode.width & 0xFF
    d[3] = h_blank & 0xFF
    d[4] = (((mode.width >> 8) & 0x0F) << 4) | ((h_blank >> 8) & 0x0F)
    d[5] = mode.height & 0xFF
    d[6] = v_blank & 0xFF
    d[7] = (((mode.height >> 8) & 0x0F) << 4) | ((v_blank >> 8) & 0x0F)
    block[54:72] = d
    block[127] = (256 - (sum(block[:127]) % 256)) % 256
    return bytes(block)


def stage_drm_dir(
    drm_dir: Path,
    mode: DisplayMode,
    *,
    edid_hex_path: Path = DEFAULT_EDID_HEX,
    connector: str = DEFAULT_CONNECTOR,
) -> Path:
    """Create `<drm_dir>/<connector>/{status,edid,modes}` readable by `flat3d-inject`."""
    conn_dir = drm_dir / connector
    conn_dir.mkdir(parents=True, exist_ok=True)
    edid_bytes = build_edid_for_mode(bytes(load_edid_hex(edid_hex_path)), mode)
    (conn_dir / "status").write_text("connected\n", encoding="utf-8")
    (conn_dir / "edid").write_bytes(edid_bytes)
    mode_lines = [mode.res_str]
    if mode.res_str != DEFAULT_RES:
        mode_lines.append(DEFAULT_RES)
    (conn_dir / "modes").write_text("\n".join(mode_lines) + "\n", encoding="utf-8")
    return drm_dir


def gamescope_command(
    mode: DisplayMode,
    cmd: list[str],
    *,
    windowed: bool = False,
) -> list[str]:
    """Build the gamescope command vector for virtual Full-SBS execution."""
    backend = "wayland" if windowed else "headless"
    return [
        "gamescope",
        "--backend",
        backend,
        "-w",
        str(mode.width),
        "-h",
        str(mode.height),
        "-W",
        str(mode.width),
        "-H",
        str(mode.height),
        "-r",
        str(mode.hz),
        "--force-windows-fullscreen",
        "--",
        *cmd,
    ]


def parse_kscreen_outputs(raw: str) -> list[KScreenOutput]:
    """Parse `kscreen-doctor -o` output into structured KScreenOutput entries."""
    clean = ANSI_RE.sub("", raw)
    outputs: list[KScreenOutput] = []
    current: dict[str, Any] | None = None

    def flush() -> None:
        if current is None:
            return
        outputs.append(
            KScreenOutput(
                name=current["name"],
                enabled=current["enabled"],
                connected=current["connected"],
                priority=current["priority"],
                x=current["x"],
                y=current["y"],
                width=current["width"],
                height=current["height"],
                scale=current["scale"],
            )
        )

    for line in clean.splitlines():
        m_out = re.match(r"^Output:\s+\d+\s+(\S+)", line)
        if m_out:
            flush()
            current = {
                "name": m_out.group(1),
                "enabled": False,
                "connected": False,
                "priority": None,
                "x": 0,
                "y": 0,
                "width": 0,
                "height": 0,
                "scale": 1.0,
            }
            continue
        if current is None:
            continue
        stripped = line.strip()
        if stripped == "enabled":
            current["enabled"] = True
        elif stripped == "connected":
            current["connected"] = True
        elif stripped.startswith("priority "):
            try:
                current["priority"] = int(stripped.split()[1])
            except (IndexError, ValueError):
                pass
        elif stripped.startswith("Geometry:"):
            m_geo = re.search(r"(-?\d+),(-?\d+)\s+(\d+)x(\d+)", stripped)
            if m_geo:
                current["x"] = int(m_geo.group(1))
                current["y"] = int(m_geo.group(2))
                current["width"] = int(m_geo.group(3))
                current["height"] = int(m_geo.group(4))
        elif stripped.startswith("Scale:"):
            try:
                current["scale"] = float(stripped.split(":", 1)[1].strip())
            except ValueError:
                pass
    flush()
    return outputs


def pick_free_loopback_port(preferred: int = 0) -> int:
    """Return `preferred` if non-zero, otherwise an available ephemeral TCP port on 127.0.0.1."""
    if preferred:
        return preferred
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def pid_alive(pid: int | None) -> bool:
    if not pid or pid <= 0:
        return False
    try:
        os.kill(pid, 0)
        return True
    except OSError:
        return False


def stop_pid(pid: int | None, timeout_s: float = 3.0) -> None:
    if not pid_alive(pid):
        return
    assert pid is not None
    try:
        os.kill(pid, signal.SIGTERM)
    except OSError:
        return
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        if not pid_alive(pid):
            return
        time.sleep(0.1)
    try:
        os.kill(pid, signal.SIGKILL)
    except OSError:
        pass


def find_flat3d_inject() -> str | None:
    found = shutil.which("flat3d-inject")
    if found:
        return found
    local_bin = Path.home() / ".local/bin/flat3d-inject"
    if local_bin.is_file() and os.access(local_bin, os.X_OK):
        return str(local_bin)
    target_bin = REPO_ROOT / "target/release/flat3d-inject"
    if target_bin.is_file() and os.access(target_bin, os.X_OK):
        return str(target_bin)
    return None


def probe_glasses_status(drm_dir: Path) -> dict[str, Any] | None:
    """Run `flat3d-inject status --json` with FLAT3D_DRM_DIR pointing at `drm_dir`."""
    binary = find_flat3d_inject()
    if not binary:
        return None
    env = os.environ.copy()
    env["FLAT3D_DRM_DIR"] = str(drm_dir)
    env.setdefault("FLAT3D_SRC_DIR", str(REPO_ROOT))
    proc = subprocess.run(
        [binary, "status", "--json"],
        env=env,
        capture_output=True,
        text=True,
        check=False,
    )
    if not proc.stdout.strip():
        return {"ok": False, "exit": proc.returncode, "stderr": proc.stderr.strip()}
    try:
        return json.loads(proc.stdout.strip().splitlines()[-1])
    except json.JSONDecodeError:
        return {"ok": False, "exit": proc.returncode, "stdout": proc.stdout.strip()}


def read_kscreen_outputs() -> list[KScreenOutput]:
    if not shutil.which("kscreen-doctor"):
        return []
    proc = subprocess.run(
        ["kscreen-doctor", "-o"],
        capture_output=True,
        text=True,
        check=False,
    )
    return parse_kscreen_outputs(proc.stdout)


def find_gamescope_pw_node() -> int | None:
    if not shutil.which("pw-dump"):
        return None
    proc = subprocess.run(["pw-dump"], capture_output=True, text=True, check=False)
    if proc.returncode != 0 or not proc.stdout.strip():
        return None
    try:
        objects = json.loads(proc.stdout)
    except json.JSONDecodeError:
        return None
    for obj in objects:
        props = obj.get("info", {}).get("props", {})
        if props.get("node.name") == "gamescope":
            node_id = obj.get("id")
            if isinstance(node_id, int):
                return node_id
    return None


def format_env_exports(session: dict[str, Any]) -> str:
    """Render shell-safe export statements for `eval \"$(tools/virtual-sbs.sh env)\"`."""
    lines = [
        f"export FLAT3D_DRM_DIR={shlex.quote(str(session['drm_dir']))}",
        f"export FLAT3D_VIRTUAL_BACKEND={shlex.quote(str(session['backend']))}",
        f"export FLAT3D_VIRTUAL_RES={shlex.quote(str(session['res']))}",
        f"export FLAT3D_VIRTUAL_HZ={shlex.quote(str(session['hz']))}",
    ]
    if session.get("output_name"):
        lines.append(f"export FLAT3D_VIRTUAL_OUTPUT={shlex.quote(str(session['output_name']))}")
    if session.get("backend") == "gamescope":
        mode = parse_mode(str(session["res"]), int(session["hz"]))
        gs_prefix = shlex.join(gamescope_command(mode, [])[:-1])
        lines.append("export ENABLE_GAMESCOPE_WSI=0")
        lines.append(f"export FLAT3D_VIRTUAL_GAMESCOPE={shlex.quote(gs_prefix)}")
    return "\n".join(lines) + "\n"


def save_session(state_dir: Path, session: dict[str, Any]) -> None:
    state_dir.mkdir(parents=True, exist_ok=True)
    (state_dir / "session.json").write_text(json.dumps(session, indent=2) + "\n", encoding="utf-8")
    (state_dir / "env.sh").write_text(format_env_exports(session), encoding="utf-8")


def load_session(state_dir: Path) -> dict[str, Any] | None:
    path = state_dir / "session.json"
    if not path.is_file():
        return None
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return None


def generate_ephemeral_cert(state_dir: Path) -> tuple[Path, Path]:
    key_path = state_dir / "krdp.key"
    crt_path = state_dir / "krdp.crt"
    subprocess.run(
        [
            "openssl",
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-keyout",
            str(key_path),
            "-out",
            str(crt_path),
            "-days",
            "1",
            "-nodes",
            "-subj",
            "/CN=localhost",
        ],
        check=True,
        capture_output=True,
        text=True,
    )
    os.chmod(key_path, 0o600)
    os.chmod(crt_path, 0o600)
    return key_path, crt_path


def apply_kwin_primary_layout(
    virtual_name: str,
    mode: DisplayMode,
    outputs: list[KScreenOutput],
) -> list[dict[str, Any]]:
    """Place `virtual_name` at 0,0 priority 1 and return saved original output metadata."""
    saved: list[dict[str, Any]] = []
    args = [
        "kscreen-doctor",
        f"output.{virtual_name}.position.0,0",
        f"output.{virtual_name}.priority.1",
    ]
    next_x = mode.width
    next_prio = 2
    for out in outputs:
        if out.name == virtual_name or not out.enabled:
            continue
        saved.append(
            {
                "name": out.name,
                "x": out.x,
                "y": out.y,
                "priority": out.priority,
            }
        )
        args.append(f"output.{out.name}.position.{next_x},0")
        args.append(f"output.{out.name}.priority.{next_prio}")
        next_x += max(out.width, 1)
        next_prio += 1
    subprocess.run(args, check=False, capture_output=True, text=True)
    return saved


def restore_kwin_layout(saved_outputs: list[dict[str, Any]]) -> None:
    if not saved_outputs or not shutil.which("kscreen-doctor"):
        return
    args = ["kscreen-doctor"]
    for out in saved_outputs:
        name = out.get("name")
        if not name:
            continue
        args.append(f"output.{name}.position.{int(out.get('x', 0))},{int(out.get('y', 0))}")
        if out.get("priority") is not None:
            args.append(f"output.{name}.priority.{int(out['priority'])}")
    if len(args) > 1:
        subprocess.run(args, check=False, capture_output=True, text=True)


def start_kwin_virtual_output(
    state_dir: Path,
    mode: DisplayMode,
    *,
    scale: str,
    port: int,
    primary: bool,
) -> dict[str, Any]:
    for tool in ("krdpserver", "sdl-freerdp3", "openssl", "kscreen-doctor"):
        if not shutil.which(tool):
            raise RuntimeError(f"required tool `{tool}` not found on PATH for --backend kwin")

    state_dir.mkdir(parents=True, exist_ok=True)
    key_path, crt_path = generate_ephemeral_cert(state_dir)
    chosen_port = pick_free_loopback_port(port)
    user = "flat3d"
    password = secrets.token_urlsafe(18)
    vm_spec = f"{mode.width}x{mode.height}@{scale}"
    expected_name = f"Virtual-{vm_spec}"

    krdp_log = (state_dir / "krdpserver.log").open("w", encoding="utf-8")
    krdp_proc = subprocess.Popen(
        [
            "krdpserver",
            "--virtual-monitor",
            vm_spec,
            "--plasma",
            "--address",
            "127.0.0.1",
            "--port",
            str(chosen_port),
            "-u",
            user,
            "-p",
            password,
            "--certificate",
            str(crt_path),
            "--certificate-key",
            str(key_path),
        ],
        stdin=subprocess.DEVNULL,
        stdout=krdp_log,
        stderr=subprocess.STDOUT,
        start_new_session=True,
    )
    krdp_log.close()

    # Wait briefly for loopback listener before connecting headless SDL dummy client.
    listen_deadline = time.monotonic() + 5.0
    while time.monotonic() < listen_deadline:
        if krdp_proc.poll() is not None:
            raise RuntimeError(f"krdpserver exited early (code {krdp_proc.returncode})")
        try:
            with socket.create_connection(("127.0.0.1", chosen_port), timeout=0.2):
                break
        except OSError:
            time.sleep(0.1)

    client_env = os.environ.copy()
    client_env["SDL_VIDEODRIVER"] = "dummy"
    client_log = (state_dir / "rdp-client.log").open("w", encoding="utf-8")
    client_proc = subprocess.Popen(
        [
            "sdl-freerdp3",
            f"/v:127.0.0.1:{chosen_port}",
            f"/u:{user}",
            f"/p:{password}",
            "/cert:ignore",
            f"/w:{mode.width}",
            f"/h:{mode.height}",
        ],
        env=client_env,
        stdin=subprocess.DEVNULL,
        stdout=client_log,
        stderr=subprocess.STDOUT,
        start_new_session=True,
    )
    client_log.close()

    matched: KScreenOutput | None = None
    deadline = time.monotonic() + 10.0
    while time.monotonic() < deadline:
        if krdp_proc.poll() is not None or client_proc.poll() is not None:
            stop_pid(client_proc.pid)
            stop_pid(krdp_proc.pid)
            raise RuntimeError(
                f"virtual monitor helper exited early (krdp={krdp_proc.poll()}, client={client_proc.poll()})"
            )
        for out in read_kscreen_outputs():
            if out.name == expected_name and out.width == mode.width and out.height == mode.height:
                matched = out
                break
        if matched is not None:
            break
        time.sleep(0.2)

    if matched is None:
        stop_pid(client_proc.pid)
        stop_pid(krdp_proc.pid)
        raise RuntimeError(
            f"timed out waiting for KWin output `{expected_name}` ({mode.res_str}) in kscreen-doctor"
        )

    saved_layout: list[dict[str, Any]] = []
    if primary:
        saved_layout = apply_kwin_primary_layout(expected_name, mode, read_kscreen_outputs())
        time.sleep(0.3)

    return {
        "output_name": expected_name,
        "port": chosen_port,
        "scale": scale,
        "primary": primary,
        "saved_layout": saved_layout,
        "pids": {
            "krdpserver": krdp_proc.pid,
            "rdp_client": client_proc.pid,
        },
    }


def cmd_stop(args: argparse.Namespace) -> int:
    state_dir = Path(args.state_dir)
    session = load_session(state_dir)
    if session:
        pids = session.get("pids") or {}
        # Stop client before server so KWin tears down the virtual output cleanly.
        for key in ("gamescope", "rdp_client", "krdpserver"):
            stop_pid(pids.get(key))
        if session.get("saved_layout"):
            time.sleep(0.2)
            restore_kwin_layout(session["saved_layout"])
    if state_dir.exists():
        shutil.rmtree(state_dir, ignore_errors=True)
    if not getattr(args, "quiet", False):
        print("stopped virtual Full-SBS session")
    return 0


def cmd_start(args: argparse.Namespace) -> int:
    state_dir = Path(args.state_dir)
    mode = parse_mode(args.res, args.hz)
    # Clean any stale session before starting a fresh one.
    if state_dir.exists():
        stop_ns = argparse.Namespace(state_dir=str(state_dir), quiet=True)
        cmd_stop(stop_ns)

    drm_dir = stage_drm_dir(
        state_dir / "drm",
        mode,
        edid_hex_path=Path(args.edid_hex),
        connector=args.connector,
    )
    session: dict[str, Any] = {
        "backend": args.backend,
        "res": mode.res_str,
        "hz": mode.hz,
        "drm_dir": str(drm_dir),
        "connector": args.connector,
        "pids": {},
    }
    if args.backend == "kwin":
        extra = start_kwin_virtual_output(
            state_dir,
            mode,
            scale=args.scale,
            port=args.port,
            primary=args.primary,
        )
        session.update(extra)
    elif args.backend == "gamescope":
        if not shutil.which("gamescope"):
            raise RuntimeError("`gamescope` not found on PATH for --backend gamescope")
    else:
        raise ValueError(f"unsupported backend: {args.backend}")

    save_session(state_dir, session)
    glasses = probe_glasses_status(drm_dir)
    if args.json:
        print(json.dumps({"ok": True, "session": session, "glasses_status": glasses}, indent=2))
    else:
        print(f"virtual Full-SBS ready ({args.backend}, {mode.label})")
        if session.get("output_name"):
            print(f"  output:         {session['output_name']}")
        print(f"  FLAT3D_DRM_DIR: {drm_dir}")
        if glasses and glasses.get("ok"):
            data = glasses.get("data", {})
            print(f"  glasses status: {data.get('glasses')} ({data.get('message')})")
        print('  load env:       eval "$(tools/virtual-sbs.sh env)"')
    return 0


def cmd_run(args: argparse.Namespace) -> int:
    cmd = list(args.command)
    if cmd and cmd[0] == "--":
        cmd = cmd[1:]
    if not cmd:
        raise ValueError("`run` requires a command after `--`")

    state_dir = Path(args.state_dir)
    mode = parse_mode(args.res, args.hz)
    drm_dir = stage_drm_dir(
        state_dir / "drm",
        mode,
        edid_hex_path=Path(args.edid_hex),
        connector=args.connector,
    )
    env = os.environ.copy()
    env["FLAT3D_DRM_DIR"] = str(drm_dir)
    env.setdefault("FLAT3D_SRC_DIR", str(REPO_ROOT))

    if args.backend == "gamescope":
        if not shutil.which("gamescope"):
            raise RuntimeError("`gamescope` not found on PATH")
        env["ENABLE_GAMESCOPE_WSI"] = "0"
        argv = gamescope_command(mode, cmd, windowed=args.windowed)
        proc = subprocess.Popen(argv, env=env)
        session = {
            "backend": "gamescope",
            "res": mode.res_str,
            "hz": mode.hz,
            "drm_dir": str(drm_dir),
            "connector": args.connector,
            "windowed": bool(args.windowed),
            "pids": {"gamescope": proc.pid},
        }
        save_session(state_dir, session)
        try:
            return proc.wait()
        finally:
            if state_dir.is_dir():
                session["pids"] = {}
                save_session(state_dir, session)

    if args.backend == "kwin":
        session = load_session(state_dir)
        started_here = False
        if not session or session.get("backend") != "kwin" or not pid_alive((session.get("pids") or {}).get("krdpserver")):
            extra = start_kwin_virtual_output(
                state_dir,
                mode,
                scale=args.scale,
                port=args.port,
                primary=args.primary,
            )
            session = {
                "backend": "kwin",
                "res": mode.res_str,
                "hz": mode.hz,
                "drm_dir": str(drm_dir),
                "connector": args.connector,
                **extra,
            }
            save_session(state_dir, session)
            started_here = True
        try:
            return subprocess.run(cmd, env=env, check=False).returncode
        finally:
            if started_here and not args.keep_alive:
                cmd_stop(argparse.Namespace(state_dir=str(state_dir), quiet=True))

    raise ValueError(f"unsupported backend: {args.backend}")


def capture_kwin_output(output_name: str, target_w: int, target_h: int, dest: Path) -> None:
    if not shutil.which("spectacle"):
        raise RuntimeError("`spectacle` not found on PATH for KWin capture")
    outputs = [o for o in read_kscreen_outputs() if o.enabled]
    target = next((o for o in outputs if o.name == output_name), None)
    if target is None:
        raise RuntimeError(f"KWin output `{output_name}` is not active")

    with tempfile.NamedTemporaryFile(suffix=".png", delete=False) as tmp:
        tmp_path = Path(tmp.name)
    try:
        subprocess.run(
            ["spectacle", "-b", "-n", "-f", "-o", str(tmp_path)],
            check=True,
            capture_output=True,
            text=True,
        )
        min_x = min(o.x for o in outputs)
        min_y = min(o.y for o in outputs)
        max_x = max(o.x + o.width for o in outputs)
        max_y = max(o.y + o.height for o in outputs)
        logical_w = max(1, max_x - min_x)
        logical_h = max(1, max_y - min_y)

        try:
            from PIL import Image  # type: ignore[import-not-found]
        except ImportError as exc:
            raise RuntimeError("Pillow (`PIL`) is required to crop KWin virtual output captures") from exc

        with Image.open(tmp_path) as full_img:
            sx = full_img.width / logical_w
            sy = full_img.height / logical_h
            left = round((target.x - min_x) * sx)
            top = round((target.y - min_y) * sy)
            right = round((target.x - min_x + target.width) * sx)
            bottom = round((target.y - min_y + target.height) * sy)
            cropped = full_img.crop((left, top, right, bottom))
            if cropped.size != (target_w, target_h):
                cropped = cropped.resize((target_w, target_h), Image.Resampling.LANCZOS)
            dest.parent.mkdir(parents=True, exist_ok=True)
            cropped.save(dest)
    finally:
        tmp_path.unlink(missing_ok=True)


def capture_gamescope_output(dest: Path) -> None:
    if not shutil.which("gst-launch-1.0"):
        raise RuntimeError("`gst-launch-1.0` not found on PATH for gamescope PipeWire capture")
    node_id = find_gamescope_pw_node()
    if node_id is None:
        raise RuntimeError("no active `gamescope` PipeWire Video/Source node found")
    dest.parent.mkdir(parents=True, exist_ok=True)
    subprocess.run(
        [
            "gst-launch-1.0",
            "-q",
            "pipewiresrc",
            f"path={node_id}",
            "num-buffers=1",
            "!",
            "videoconvert",
            "!",
            "pngenc",
            "!",
            "filesink",
            f"location={dest}",
        ],
        check=True,
        timeout=15,
    )


def cmd_capture(args: argparse.Namespace) -> int:
    state_dir = Path(args.state_dir)
    session = load_session(state_dir)
    if not session:
        raise RuntimeError(f"no active virtual Full-SBS session in {state_dir}")
    dest = Path(args.output)
    mode = parse_mode(str(session["res"]), int(session["hz"]))
    if session.get("backend") == "kwin":
        capture_kwin_output(str(session["output_name"]), mode.width, mode.height, dest)
    elif session.get("backend") == "gamescope":
        capture_gamescope_output(dest)
    else:
        raise RuntimeError(f"unsupported backend: {session.get('backend')}")
    print(dest)
    return 0


def cmd_env(args: argparse.Namespace) -> int:
    state_dir = Path(args.state_dir)
    session = load_session(state_dir)
    if not session:
        raise RuntimeError(f"no active virtual Full-SBS session in {state_dir}")
    sys.stdout.write(format_env_exports(session))
    return 0


def cmd_status(args: argparse.Namespace) -> int:
    state_dir = Path(args.state_dir)
    session = load_session(state_dir)
    if not session:
        payload = {"active": False, "state_dir": str(state_dir)}
        if args.json:
            print(json.dumps(payload, indent=2))
        else:
            print("virtual Full-SBS: inactive")
        return 1

    pids = session.get("pids") or {}
    pid_status = {name: pid_alive(pid) for name, pid in pids.items()}
    drm_dir = Path(session["drm_dir"])
    glasses = probe_glasses_status(drm_dir) if drm_dir.is_dir() else None
    kwin_output = None
    gamescope_node = None
    if session.get("backend") == "kwin":
        out_name = session.get("output_name")
        match = next((o for o in read_kscreen_outputs() if o.name == out_name), None)
        if match:
            kwin_output = {
                "name": match.name,
                "geometry": f"{match.x},{match.y} {match.width}x{match.height}",
                "scale": match.scale,
                "priority": match.priority,
            }
        active = bool(kwin_output) and all(pid_status.values())
    else:
        gamescope_node = find_gamescope_pw_node()
        active = drm_dir.is_dir()

    payload = {
        "active": active,
        "backend": session.get("backend"),
        "res": session.get("res"),
        "hz": session.get("hz"),
        "drm_dir": str(drm_dir),
        "pids": pid_status,
        "kwin_output": kwin_output,
        "gamescope_pw_node": gamescope_node,
        "glasses_status": glasses,
    }
    if args.json:
        print(json.dumps(payload, indent=2))
    else:
        state_word = "active" if active else "degraded"
        print(f"virtual Full-SBS: {state_word} ({session.get('backend')} {session.get('res')}@{session.get('hz')})")
        print(f"  FLAT3D_DRM_DIR: {drm_dir}")
        if kwin_output:
            print(f"  kwin output:    {kwin_output['name']} ({kwin_output['geometry']}, scale {kwin_output['scale']})")
        if gamescope_node is not None:
            print(f"  gamescope node: {gamescope_node}")
        if glasses and glasses.get("ok"):
            data = glasses.get("data", {})
            print(f"  glasses status: {data.get('glasses')} ({data.get('message')})")
    return 0 if active else 1


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="virtual-sbs",
        description="Manage a zero-root virtual Full-SBS display and FLAT3D_DRM_DIR override.",
    )
    sub = parser.add_subparsers(dest="subcommand", required=True)

    def add_common(p: argparse.ArgumentParser) -> None:
        p.add_argument("--state-dir", default=str(default_state_dir()), help="session state directory")

    p_start = sub.add_parser("start", help="start virtual Full-SBS display and stage FLAT3D_DRM_DIR")
    add_common(p_start)
    p_start.add_argument("--res", default=DEFAULT_RES, help="resolution WxH or WxH@Hz (default: 3840x1080)")
    p_start.add_argument("--hz", type=int, default=None, help="refresh rate in Hz (default: 60)")
    p_start.add_argument("--backend", choices=("kwin", "gamescope"), default="kwin")
    p_start.add_argument("--scale", default=DEFAULT_SCALE, help="KWin output scale (default: 1)")
    p_start.add_argument("--port", type=int, default=0, help="localhost TCP port for krdpserver (0 = auto)")
    p_start.add_argument("--primary", action="store_true", help="place KWin virtual output at 0,0 priority 1")
    p_start.add_argument("--edid-hex", default=str(DEFAULT_EDID_HEX), help="path to base 3D EDID hex file")
    p_start.add_argument("--connector", default=DEFAULT_CONNECTOR, help="staged DRM connector name")
    p_start.add_argument("--json", action="store_true", help="emit JSON output")
    p_start.set_defaults(func=cmd_start)

    p_run = sub.add_parser("run", help="run a command on the virtual Full-SBS display with FLAT3D_DRM_DIR")
    add_common(p_run)
    p_run.add_argument("--res", default=DEFAULT_RES, help="resolution WxH or WxH@Hz (default: 3840x1080)")
    p_run.add_argument("--hz", type=int, default=None, help="refresh rate in Hz (default: 60)")
    p_run.add_argument("--backend", choices=("kwin", "gamescope"), default="gamescope")
    p_run.add_argument("--windowed", action="store_true", help="use gamescope wayland window instead of headless")
    p_run.add_argument("--scale", default=DEFAULT_SCALE, help="KWin output scale (default: 1)")
    p_run.add_argument("--port", type=int, default=0, help="localhost TCP port for krdpserver (0 = auto)")
    p_run.add_argument("--primary", action="store_true", help="place KWin virtual output at 0,0 priority 1")
    p_run.add_argument("--keep-alive", action="store_true", help="keep KWin virtual output up after command exits")
    p_run.add_argument("--edid-hex", default=str(DEFAULT_EDID_HEX), help="path to base 3D EDID hex file")
    p_run.add_argument("--connector", default=DEFAULT_CONNECTOR, help="staged DRM connector name")
    p_run.add_argument("command", nargs=argparse.REMAINDER, help="command to run after --")
    p_run.set_defaults(func=cmd_run)

    p_capture = sub.add_parser("capture", help="capture a PNG frame from the active virtual display")
    add_common(p_capture)
    p_capture.add_argument("output", help="destination PNG path")
    p_capture.set_defaults(func=cmd_capture)

    p_env = sub.add_parser("env", help="print shell export lines for the active virtual session")
    add_common(p_env)
    p_env.set_defaults(func=cmd_env)

    p_status = sub.add_parser("status", help="inspect the active virtual Full-SBS session")
    add_common(p_status)
    p_status.add_argument("--json", action="store_true", help="emit JSON output")
    p_status.set_defaults(func=cmd_status)

    p_stop = sub.add_parser("stop", help="stop the virtual Full-SBS display and clean temporary files")
    add_common(p_stop)
    p_stop.set_defaults(func=cmd_stop)

    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    try:
        return int(args.func(args))
    except (ValueError, RuntimeError, subprocess.CalledProcessError) as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
