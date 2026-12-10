#!/usr/bin/env python3
"""
Mesh Consumer Microservice

A continuous client service implementing a hybrid contract watcher (Linux inotify via ctypes
with low-latency polling fallback) that monitors /shared/contracts/manifest.json.
On contract mutation, calculates microsecond detection latency, verifies cryptographic SHA-256
integrity, updates its in-memory API dispatcher without container restarts, and executes
queries against the Producer over internal Docker DNS.
"""

import os
import sys
import json
import time
import hashlib
import select
import signal
import urllib.request
import urllib.error
from typing import Dict, Any, Optional, List

SCHEMA_DIR = os.environ.get("SCHEMA_DIR", "/shared/contracts")
PRODUCER_URL = os.environ.get("PRODUCER_URL", "http://mesh-producer:8000").rstrip("/")
METRICS_DIR = os.path.join(SCHEMA_DIR, "metrics")
HANDOFF_METRICS_FILE = os.path.join(METRICS_DIR, "handoff_events.json")

# In-memory contract state
current_manifest: Optional[Dict[str, Any]] = None
active_endpoints: List[Dict[str, str]] = []
last_seen_sequence: int = -1
last_mtime_ns: int = 0


# Try to initialize inotify via libc ctypes
INOTIFY_FD: Optional[int] = None
WATCH_WD: Optional[int] = None

try:
    import ctypes
    import ctypes.util

    libc_name = ctypes.util.find_library("c")
    if libc_name:
        libc = ctypes.CDLL(libc_name)
    else:
        libc = ctypes.CDLL("libc.so.6")

    # inotify_init1(int flags)
    if hasattr(libc, "inotify_init1") and hasattr(libc, "inotify_add_watch"):
        libc.inotify_init1.argtypes = [ctypes.c_int]
        libc.inotify_init1.restype = ctypes.c_int
        libc.inotify_add_watch.argtypes = [ctypes.c_int, ctypes.c_char_p, ctypes.c_uint32]
        libc.inotify_add_watch.restype = ctypes.c_int

        INOTIFY_FD = libc.inotify_init1(0)
except Exception as e:
    INOTIFY_FD = None


def setup_inotify_watch():
    global INOTIFY_FD, WATCH_WD
    if INOTIFY_FD is not None and INOTIFY_FD >= 0:
        if os.path.exists(SCHEMA_DIR):
            try:
                # IN_MODIFY (2), IN_CLOSE_WRITE (8), IN_MOVED_TO (128), IN_CREATE (256)
                mask = 0x00000002 | 0x00000008 | 0x00000080 | 0x00000100
                WATCH_WD = libc.inotify_add_watch(
                    INOTIFY_FD, SCHEMA_DIR.encode("utf-8"), mask
                )
            except Exception:
                WATCH_WD = None


def record_handoff_metric(event_data: Dict[str, Any]):
    os.makedirs(METRICS_DIR, exist_ok=True)
    events = []
    if os.path.exists(HANDOFF_METRICS_FILE):
        try:
            with open(HANDOFF_METRICS_FILE, "r", encoding="utf-8") as f:
                events = json.load(f)
                if not isinstance(events, list):
                    events = []
        except Exception:
            events = []

    events.append(event_data)
    tmp_path = os.path.join(METRICS_DIR, f"handoff_events.tmp.{os.getpid()}")
    try:
        with open(tmp_path, "w", encoding="utf-8") as f:
            json.dump(events, f, indent=2)
            f.flush()
            os.fsync(f.fileno())
        os.replace(tmp_path, HANDOFF_METRICS_FILE)
    except Exception as e:
        print(f"[Consumer] Error recording metrics: {e}", file=sys.stderr)


def query_producer(path: str) -> Dict[str, Any]:
    url = f"{PRODUCER_URL}{path}"
    try:
        req = urllib.request.Request(url, headers={"User-Agent": "MeshConsumer/1.0"})
        with urllib.request.urlopen(req, timeout=3.0) as resp:
            data = resp.read().decode("utf-8")
            return {
                "status_code": resp.status,
                "data": json.loads(data) if data else {},
                "url": url,
            }
    except urllib.error.HTTPError as e:
        return {"status_code": e.code, "error": str(e), "url": url}
    except Exception as e:
        return {"status_code": 0, "error": str(e), "url": url}


def inspect_and_sync_contract() -> bool:
    """
    Checks if manifest.json has been updated.
    If updated, validates SHA256 of openapi.json, measures handoff latency,
    records handoff metric, and reloads active endpoints in memory.
    """
    global current_manifest, active_endpoints, last_seen_sequence, last_mtime_ns

    manifest_path = os.path.join(SCHEMA_DIR, "manifest.json")
    if not os.path.exists(manifest_path):
        return False

    try:
        st = os.stat(manifest_path)
    except OSError:
        return False

    t_detect_ns = time.time_ns()

    try:
        with open(manifest_path, "r", encoding="utf-8") as f:
            manifest = json.load(f)
    except Exception:
        # File might be mid-rename (though os.replace is atomic)
        return False

    seq = manifest.get("sequence", 0)
    if seq == last_seen_sequence:
        return False

    # New contract detected!
    write_ts_ns = manifest.get("timestamp_ns", t_detect_ns)
    latency_ms = max(0.0, (t_detect_ns - write_ts_ns) / 1_000_000.0)

    # Validate openapi.json sha256
    schema_path = os.path.join(SCHEMA_DIR, manifest.get("schema_file", "openapi.json"))
    verified = False
    if os.path.exists(schema_path):
        try:
            with open(schema_path, "rb") as f:
                actual_sha = hashlib.sha256(f.read()).hexdigest()
            verified = (actual_sha == manifest.get("schema_sha256"))
        except Exception:
            verified = False

    last_seen_sequence = seq
    last_mtime_ns = st.st_mtime_ns
    current_manifest = manifest
    active_endpoints = manifest.get("active_endpoints", [])

    event_record = {
        "event": "contract_updated",
        "version": manifest.get("version"),
        "sequence": seq,
        "write_timestamp_ns": write_ts_ns,
        "detect_timestamp_ns": t_detect_ns,
        "latency_ms": round(latency_ms, 4),
        "verified": verified,
        "pass": latency_ms < 500.0,
    }
    record_handoff_metric(event_record)

    print(
        f"[Consumer] DETECTED contract v{manifest.get('version')} (seq={seq}) in {latency_ms:.3f} ms "
        f"[Verified SHA256: {verified}]",
        flush=True,
    )
    return True


def run_watcher_loop():
    print(f"[Consumer] Starting hybrid contract watcher on {SCHEMA_DIR}...", flush=True)
    setup_inotify_watch()

    # Initial probe
    inspect_and_sync_contract()

    # Query producer health over internal Docker bridge network
    res = query_producer("/health")
    print(f"[Consumer] Initial probe to {PRODUCER_URL}/health: status={res.get('status_code')}", flush=True)

    while True:
        detected = False
        if INOTIFY_FD is not None and INOTIFY_FD >= 0:
            try:
                r, _, _ = select.select([INOTIFY_FD], [], [], 0.03)
                if r:
                    # Drain inotify buffer
                    os.read(INOTIFY_FD, 4096)
                    detected = inspect_and_sync_contract()
            except Exception:
                pass

        if not detected:
            # Fallback polling (every 30ms)
            inspect_and_sync_contract()
            time.sleep(0.03)


def main():
    args = sys.argv[1:]
    cmd = args[0] if args else "run"

    if cmd == "query":
        endpoint = args[1] if len(args) > 1 else "/health"
        res = query_producer(endpoint)
        print(json.dumps(res, indent=2))
        sys.exit(0 if res.get("status_code") in [200, 201] else 1)

    elif cmd == "status":
        inspect_and_sync_contract()
        print(
            json.dumps(
                {
                    "current_manifest": current_manifest,
                    "active_endpoints": active_endpoints,
                    "last_seen_sequence": last_seen_sequence,
                },
                indent=2,
            )
        )
        sys.exit(0)

    elif cmd == "run":
        def sig_handler(signum, frame):
            print(f"[Consumer] Exiting on signal {signum}", flush=True)
            sys.exit(0)

        signal.signal(signal.SIGINT, sig_handler)
        signal.signal(signal.SIGTERM, sig_handler)
        run_watcher_loop()
    else:
        print(f"Unknown command {cmd}. Available: run, query, status", file=sys.stderr)
        sys.exit(1)


if __name__ == "__main__":
    main()
