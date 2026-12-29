#!/usr/bin/env python3
"""Shop Platform Order Worker: consumes Redis queue, fulfills in Postgres, writes atomic ext4 receipts."""

import json
import os
import signal
import socket
import subprocess
import sys
import time
from datetime import datetime, timezone

PG_HOST = os.environ.get("POSTGRES_HOST", "postgres")
PG_PORT = str(os.environ.get("POSTGRES_PORT", "5432"))
PG_DB = os.environ.get("POSTGRES_DB", "shop")
PG_USER = os.environ.get("POSTGRES_USER", "shop")
PG_PASSWORD = os.environ.get("POSTGRES_PASSWORD", "shop_secret_2026")

REDIS_HOST = os.environ.get("REDIS_HOST", "redis")
REDIS_PORT = int(os.environ.get("REDIS_PORT", "6379"))
REDIS_QUEUE_KEY = os.environ.get("REDIS_QUEUE_KEY", "orders:queue")
REDIS_EVENTS_CHANNEL = os.environ.get("REDIS_EVENTS_CHANNEL", "orders:events")

CONTRACTS_DIR = os.environ.get("CONTRACTS_DIR", "/shared/contracts")
RECEIPTS_DIR = os.environ.get("RECEIPTS_DIR", "/shared/contracts/receipts")
WORKER_ID = os.environ.get("WORKER_ID", socket.gethostname())

RUNNING = True


def sql_str(value: str) -> str:
    return "'" + str(value).replace("'", "''") + "'"


def pg_exec(sql: str) -> str:
    env = os.environ.copy()
    env["PGPASSWORD"] = PG_PASSWORD
    proc = subprocess.run(
        [
            "psql",
            "-h",
            PG_HOST,
            "-p",
            PG_PORT,
            "-U",
            PG_USER,
            "-d",
            PG_DB,
            "-v",
            "ON_ERROR_STOP=1",
            "-t",
            "-A",
            "-c",
            sql,
        ],
        env=env,
        capture_output=True,
        text=True,
        timeout=10,
        check=False,
    )
    if proc.returncode != 0:
        raise RuntimeError(f"psql failed ({proc.returncode}): {proc.stderr.strip()}")
    return proc.stdout.strip()


def _read_resp_line(f) -> bytes:
    line = f.readline()
    if not line:
        raise ConnectionError("Redis closed connection")
    return line.rstrip(b"\r\n")


def _read_resp(f):
    line = _read_resp_line(f)
    prefix = line[:1]
    body = line[1:]
    if prefix == b"+":
        return body.decode("utf-8", errors="replace")
    if prefix == b"-":
        raise RuntimeError(body.decode("utf-8", errors="replace"))
    if prefix == b":":
        return int(body)
    if prefix == b"$":
        length = int(body)
        if length < 0:
            return None
        data = f.read(length)
        f.read(2)
        return data.decode("utf-8", errors="replace")
    if prefix == b"*":
        count = int(body)
        if count < 0:
            return None
        return [_read_resp(f) for _ in range(count)]
    raise RuntimeError(f"Unexpected RESP prefix: {prefix!r}")


def redis_cmd(*args, timeout: float = 5.0):
    buf = [f"*{len(args)}\r\n".encode("utf-8")]
    for arg in args:
        raw = str(arg).encode("utf-8")
        buf.append(f"${len(raw)}\r\n".encode("utf-8"))
        buf.append(raw)
        buf.append(b"\r\n")
    payload = b"".join(buf)
    with socket.create_connection((REDIS_HOST, REDIS_PORT), timeout=timeout) as sock:
        sock.settimeout(timeout)
        sock.sendall(payload)
        f = sock.makefile("rb")
        try:
            return _read_resp(f)
        finally:
            f.close()


def atomic_write_json(path: str, payload: dict):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    tmp_path = f"{path}.tmp.{os.getpid()}"
    data = json.dumps(payload, indent=2).encode("utf-8")
    with open(tmp_path, "wb") as f:
        f.write(data)
        f.flush()
        os.fsync(f.fileno())
    os.replace(tmp_path, path)


def write_heartbeat(fulfilled_session: int):
    atomic_write_json(
        os.path.join(CONTRACTS_DIR, "worker_heartbeat.json"),
        {
            "worker_id": WORKER_ID,
            "status": "running",
            "fulfilled_session": fulfilled_session,
            "updated_at": datetime.now(timezone.utc).isoformat(),
        },
    )


def fulfill_job(job: dict) -> dict:
    order_id = int(job["order_id"])
    enqueued_at = float(job.get("enqueued_at", time.time()))
    processing_ms = round(max(0.01, (time.time() - enqueued_at) * 1000.0), 2)

    updated_json = pg_exec(
        "WITH upd AS ("
        f"  UPDATE orders SET status = 'FULFILLED', worker_id = {sql_str(WORKER_ID)}, "
        f"    processing_ms = {processing_ms:.2f}, fulfilled_at = NOW() "
        f"  WHERE id = {order_id} "
        "  RETURNING id, customer, item, quantity, unit_price::float8, total_amount::float8, "
        "    status, worker_id, processing_ms, created_at, fulfilled_at"
        "), evt AS ("
        "  INSERT INTO order_events (order_id, event_type, detail) "
        f"  SELECT id, 'FULFILLED', jsonb_build_object('worker_id', {sql_str(WORKER_ID)}, 'processing_ms', {processing_ms:.2f}) FROM upd"
        ") "
        "SELECT row_to_json(upd) FROM upd;"
    )
    if not updated_json:
        raise RuntimeError(f"Order {order_id} missing in Postgres")
    order = json.loads(updated_json)

    receipt = {
        "receipt_id": f"rcpt-{order_id:06d}",
        "order_id": order["id"],
        "customer": order["customer"],
        "item": order["item"],
        "quantity": order["quantity"],
        "unit_price": order["unit_price"],
        "total_amount": order["total_amount"],
        "status": "FULFILLED",
        "worker_id": WORKER_ID,
        "processing_ms": processing_ms,
        "fulfilled_at": order["fulfilled_at"],
        "bus_path": os.path.join(RECEIPTS_DIR, f"receipt-{order_id:06d}.json"),
    }
    atomic_write_json(receipt["bus_path"], receipt)

    redis_cmd("INCR", "orders:fulfilled_count")
    redis_cmd(
        "PUBLISH",
        REDIS_EVENTS_CHANNEL,
        json.dumps({"event": "FULFILLED", "order_id": order_id, "receipt_id": receipt["receipt_id"]}),
    )
    return receipt


def _stop(_sig, _frame):
    global RUNNING
    RUNNING = False


def main():
    signal.signal(signal.SIGTERM, _stop)
    signal.signal(signal.SIGINT, _stop)
    os.makedirs(RECEIPTS_DIR, exist_ok=True)

    # Wait for Redis + Postgres
    deadline = time.monotonic() + 45.0
    while RUNNING and time.monotonic() < deadline:
        try:
            if redis_cmd("PING") == "PONG" and pg_exec("SELECT 1;") == "1":
                break
        except Exception:  # noqa: BLE001
            time.sleep(0.5)

    print(
        f"[order-worker] {WORKER_ID} consuming Redis queue '{REDIS_QUEUE_KEY}' -> '{RECEIPTS_DIR}'",
        flush=True,
    )
    fulfilled_session = 0
    last_hb = 0.0

    while RUNNING:
        now = time.monotonic()
        if now - last_hb >= 3.0:
            try:
                write_heartbeat(fulfilled_session)
                last_hb = now
            except Exception as exc:  # noqa: BLE001
                print(f"[order-worker] heartbeat error: {exc}", flush=True)

        try:
            res = redis_cmd("BRPOP", REDIS_QUEUE_KEY, "1", timeout=3.0)
            if not res or len(res) < 2:
                continue
            job = json.loads(res[1])
            receipt = fulfill_job(job)
            fulfilled_session += 1
            write_heartbeat(fulfilled_session)
            last_hb = time.monotonic()
            print(
                f"[order-worker] FULFILLED order={receipt['order_id']} "
                f"total={receipt['total_amount']:.2f} latency={receipt['processing_ms']}ms "
                f"receipt={receipt['receipt_id']}",
                flush=True,
            )
        except Exception as exc:  # noqa: BLE001
            if RUNNING:
                print(f"[order-worker] loop error: {exc}", flush=True)
                time.sleep(0.5)

    print("[order-worker] Shutting down cleanly.", flush=True)
    sys.exit(0)


if __name__ == "__main__":
    main()
