"""Report this Mac's CPU, memory and GPU load as JSON, for Loom's Runtime page.

Listens on 127.0.0.1 only: it has no authentication, so Loom reaches it through
the same SSH tunnel as Ollama. Needs no root and only the standard library.
Installed as a service by `headless-mac.sh install-metrics`.
"""

import ctypes
import json
import re
import subprocess
import sys
import time
from http.server import BaseHTTPRequestHandler, HTTPServer

DEFAULT_PORT = 11435
MIB = 1024 * 1024
PRESSURE = {1: "normal", 2: "warning", 4: "critical"}

HOST_CPU_LOAD_INFO = 3
CPU_IDLE = 2  # order: user, system, idle, nice

libc = ctypes.CDLL("/usr/lib/libSystem.dylib")


def run(*args):
    return subprocess.run(
        args, capture_output=True, text=True, timeout=5, check=True
    ).stdout


def sysctl(name):
    return run("/usr/sbin/sysctl", "-n", name).strip()


def cpu_ticks():
    ticks = (ctypes.c_uint32 * 4)()
    count = ctypes.c_uint32(4)
    if libc.host_statistics(HOST, HOST_CPU_LOAD_INFO, ticks, ctypes.byref(count)):
        raise OSError("host_statistics failed")
    return list(ticks)


def cpu_pct(before, after):
    # The kernel's counters are 32-bit and wrap.
    delta = [(b - a) % 2**32 for a, b in zip(before, after)]
    total = sum(delta)
    return round(100 * (total - delta[CPU_IDLE]) / total, 1) if total else 0.0


def parse_vm_stat(text):
    """Used memory in MiB, counted as Activity Monitor does (no file cache)."""
    page = int(re.search(r"page size of (\d+) bytes", text)[1])

    def pages(label):
        return int(re.search(rf"^{label}:\s+(\d+)\.", text, re.M)[1])

    used = (
        pages("Anonymous pages")
        - pages("Pages purgeable")
        + pages("Pages wired down")
        + pages("Pages occupied by compressor")
    )
    return used * page // MIB


def parse_swap(text):
    return round(float(re.search(r"used = ([\d.]+)M", text)[1]))


def parse_gpu(text):
    def value(key):
        match = re.search(rf'"{re.escape(key)}"\s*=\s*(\d+)', text)
        return int(match[1]) if match else None

    in_use = value("In use system memory")
    return {
        "gpu_pct": value("Device Utilization %"),
        "gpu_mem_mib": None if in_use is None else in_use // MIB,
        "gpu_cores": value("gpu-core-count"),
    }


class Sampler:
    def __init__(self):
        self.name = run("/usr/sbin/scutil", "--get", "ComputerName").strip()
        self.chip = sysctl("machdep.cpu.brand_string")
        self.mem_total_mib = int(sysctl("hw.memsize")) // MIB
        self.ticks = cpu_ticks()
        self.taken = time.monotonic()
        self.latest = None

    def read(self):
        # CPU load is the change since the last sample, so requests close
        # together share one instead of measuring a near-empty interval.
        elapsed = time.monotonic() - self.taken
        if self.latest is None and elapsed < 0.5:
            time.sleep(0.5 - elapsed)
        elif self.latest is not None and elapsed < 1:
            return self.latest
        ticks = cpu_ticks()
        sample = {
            "name": self.name,
            "chip": self.chip,
            "cpu_pct": cpu_pct(self.ticks, ticks),
            "mem_used_mib": parse_vm_stat(run("/usr/bin/vm_stat")),
            "mem_total_mib": self.mem_total_mib,
            "mem_pressure": PRESSURE[
                int(sysctl("kern.memorystatus_vm_pressure_level"))
            ],
            "swap_used_mib": parse_swap(sysctl("vm.swapusage")),
            **parse_gpu(
                run("/usr/sbin/ioreg", "-r", "-d1", "-w0", "-c", "IOAccelerator")
            ),
        }
        self.ticks, self.taken, self.latest = ticks, time.monotonic(), sample
        return sample


class Handler(BaseHTTPRequestHandler):
    timeout = 5  # one stuck client must not block the next

    def do_GET(self):
        if self.path != "/metrics":
            self.send_error(404)
            return
        try:
            body = json.dumps(self.server.sampler.read()).encode()
        except Exception as error:
            print(f"sample failed: {error!r}", file=sys.stderr, flush=True)
            self.send_error(500)
            return
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args):
        pass  # polled every 2 s


HOST = libc.mach_host_self()

if __name__ == "__main__":
    port = int(sys.argv[1]) if len(sys.argv) > 1 else DEFAULT_PORT
    server = HTTPServer(("127.0.0.1", port), Handler)
    server.sampler = Sampler()
    server.serve_forever()
