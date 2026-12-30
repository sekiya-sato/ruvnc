"""Run examples/bench.rs through scripts/wan-relay.py for each link, scene and build.

  cargo build --release --example bench
  python scripts/bench.py --build new=target/release/examples/bench.exe [--build old=...]
      [--scenes typing,scroll,window,video,static] [--links 512:100,3000:40] [--seconds 20]
      [--image screen_1920x1200.bgra] [--mode jpeg|lossless|adaptive] [--out results.jsonl]

A link is DOWN_KBPS:RTT_MS; 0:0 connects without the relay, as on a fast LAN. Each run starts
a bench server, a relay and a bench client. On Windows, server_cpu and client_cpu are the
processor time of each process in ms per second of the run, start-up and first screen included.
"""

import argparse
import ctypes
import json
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
COLUMNS = ("first_ms", "fps", "kbps", "kb_per_frame", "latency_p50", "latency_p95", "quality",
           "server_cpu", "client_cpu")


def cpu_ms(process):
    """終わったプロセスも含めた、ユーザーとカーネルの CPU 時間の合計 (ミリ秒)。"""
    if sys.platform != "win32":
        return None
    times = [ctypes.c_ulonglong() for _ in range(4)]
    handle = ctypes.c_void_p(int(process._handle))
    if not ctypes.windll.kernel32.GetProcessTimes(handle, *map(ctypes.byref, times)):
        return None
    return (times[2].value + times[3].value) / 10_000


def run(binary, scene, down, rtt, args):
    server_port, relay_port = args.port, args.port + 1
    server_args = [binary, "server", "--port", str(server_port), "--scene", scene]
    if args.image:
        server_args += ["--image", args.image]
    server = subprocess.Popen(server_args, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    relay = None if down == 0 else subprocess.Popen(
        [sys.executable, "-I", str(ROOT / "scripts" / "wan-relay.py"), "127.0.0.1",
         str(server_port), "--local-port", str(relay_port), "--rtt-ms", str(rtt),
         "--down-kbps", str(down), "--up-kbps", str(max(128, down // 4))],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    time.sleep(1.0)
    client_args = [binary, "client", f"127.0.0.1::{relay_port if relay else server_port}",
                   "--seconds", "0" if scene == "static" else str(args.seconds)]
    client_args += ["--scene", scene] + (["--image", args.image] if args.image else [])
    client_args += {"jpeg": [], "lossless": ["--lossless"],
                    "adaptive": ["--adaptive-quality"]}[args.mode]
    client = subprocess.Popen(client_args, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                              text=True, encoding="utf-8", errors="replace")
    started = time.monotonic()
    try:
        output, errors = client.communicate(timeout=args.seconds + 120)
        if client.returncode != 0:
            return {"error": errors.strip()[:200]}
        elapsed = time.monotonic() - started
        cpu = {name: round(used / elapsed, 1)
               for name, process in (("server_cpu", server), ("client_cpu", client))
               if (used := cpu_ms(process)) is not None}
        return {**json.loads(output.strip().splitlines()[-1]), **cpu}
    except subprocess.TimeoutExpired:
        return {"error": "timeout"}
    finally:
        for process in filter(None, (client, relay, server)):
            process.kill()
            process.wait()


def main():
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--build", action="append", required=True, help="LABEL=PATH")
    parser.add_argument("--scenes", default="static,typing,scroll,window,video,mixed")
    parser.add_argument("--links", default="256:150,512:100,1000:80,3000:40,10000:20")
    parser.add_argument("--seconds", type=float, default=20)
    parser.add_argument("--image")
    parser.add_argument("--port", type=int, default=15990,
                        help="server port; the relay uses the next one. Vary it to run in parallel")
    parser.add_argument("--mode", choices=("jpeg", "lossless", "adaptive"), default="jpeg")
    parser.add_argument("--out")
    args = parser.parse_args()
    builds = [build.split("=", 1) for build in args.build]
    out = open(args.out, "a", encoding="utf-8") if args.out else None
    print("link        scene   build  " + "  ".join(f"{c:>12}" for c in COLUMNS), flush=True)
    for link in args.links.split(","):
        down, rtt = (int(part) for part in link.split(":"))
        for scene in args.scenes.split(","):
            for label, binary in builds:
                result = run(binary, scene, down, rtt, args)
                row = {"link_kbps": down, "rtt_ms": rtt, "scene": scene, "build": label,
                       "mode": args.mode, **result}
                if out:
                    out.write(json.dumps(row) + "\n")
                    out.flush()
                shown = (result["error"] if "error" in result else
                         "  ".join(f"{result.get(c, ''):>12}" for c in COLUMNS))
                print(f"{down:>6}/{rtt:<4} {scene:7} {label:6} {shown}", flush=True)


if __name__ == "__main__":
    main()
