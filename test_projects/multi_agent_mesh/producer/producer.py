#!/usr/bin/env python3
"""
Mesh Producer Microservice

A zero-dependency standard library REST HTTP server that publishes OpenAPI contracts
and schemas to a shared ext4 named volume bus (/shared/contracts) using atomic staging
and POSIX rename (os.replace).
"""

import os
import sys
import json
import time
import hashlib
import datetime
import signal
from http.server import HTTPServer, BaseHTTPRequestHandler
from typing import Dict, Any, List

PORT = int(os.environ.get("PORT", "8000"))
SCHEMA_DIR = os.environ.get("SCHEMA_DIR", "/shared/contracts")
SERVICE_NAME = os.environ.get("SERVICE_NAME", "mesh-producer")

START_TIME = time.time()

# In-memory database of items
ITEMS_DB: List[Dict[str, Any]] = [
    {"id": "item-001", "name": "Telemetry Node", "category": "sensors", "price": 49.99},
    {"id": "item-002", "name": "Edge Gateway", "category": "networking", "price": 129.50},
    {"id": "item-003", "name": "Control Bus Linker", "category": "core", "price": 19.95},
]

CURRENT_VERSION = "1.0.0"
SEQUENCE_COUNTER = 1


def generate_openapi_spec(version: str) -> Dict[str, Any]:
    spec = {
        "openapi": "3.0.3",
        "info": {
            "title": "Mesh Producer Service API",
            "version": version,
            "description": "High-speed multi-agent microservice contract",
        },
        "servers": [{"url": f"http://{SERVICE_NAME}:{PORT}"}],
        "paths": {
            "/health": {
                "get": {
                    "summary": "Service health check",
                    "responses": {"200": {"description": "Service is healthy"}},
                }
            },
            "/api/v1/items": {
                "get": {
                    "summary": "List all items (v1)",
                    "responses": {"200": {"description": "List of items"}},
                },
                "post": {
                    "summary": "Create new item (v1)",
                    "responses": {"201": {"description": "Item created"}},
                },
            },
        },
    }

    if version.startswith("2."):
        spec["paths"]["/api/v2/items"] = {
            "get": {
                "summary": "List enriched items with metadata (v2)",
                "responses": {"200": {"description": "Enriched items list"}},
            },
            "post": {
                "summary": "Create item with tags and currency (v2)",
                "responses": {"201": {"description": "Item created"}},
            },
        }

    return spec


def generate_client_sdk(version: str) -> str:
    return f'''# Auto-generated zero-dependency Python client for {SERVICE_NAME}
# Contract version: {version}
import urllib.request
import json

class MeshProducerClient:
    def __init__(self, base_url="http://{SERVICE_NAME}:{PORT}"):
        self.base_url = base_url.rstrip("/")

    def get_health(self):
        with urllib.request.urlopen(f"{{self.base_url}}/health") as resp:
            return json.loads(resp.read().decode())

    def get_items_v1(self):
        with urllib.request.urlopen(f"{{self.base_url}}/api/v1/items") as resp:
            return json.loads(resp.read().decode())

    def get_items_v2(self):
        with urllib.request.urlopen(f"{{self.base_url}}/api/v2/items") as resp:
            return json.loads(resp.read().decode())
'''


def publish_contract(version: str, sequence: int) -> Dict[str, Any]:
    """
    Executes the Atomic Publishing Protocol:
    1. Generates openapi.json and client_sdk.py.
    2. Writes to /shared/contracts/.tmp/<file>.<pid> with flush() & fsync().
    3. Uses os.replace() for atomic rename.
    4. Writes manifest.json with SHA-256 hashes and timestamp_ns as transaction commit.
    """
    os.makedirs(SCHEMA_DIR, exist_ok=True)
    tmp_dir = os.path.join(SCHEMA_DIR, ".tmp")
    os.makedirs(tmp_dir, exist_ok=True)
    metrics_dir = os.path.join(SCHEMA_DIR, "metrics")
    os.makedirs(metrics_dir, exist_ok=True)

    pid = os.getpid()

    # 1. OpenAPI specification
    spec = generate_openapi_spec(version)
    spec_bytes = json.dumps(spec, indent=2).encode("utf-8")
    spec_sha256 = hashlib.sha256(spec_bytes).hexdigest()

    tmp_spec_path = os.path.join(tmp_dir, f"openapi.json.{pid}")
    with open(tmp_spec_path, "wb") as f:
        f.write(spec_bytes)
        f.flush()
        os.fsync(f.fileno())
    final_spec_path = os.path.join(SCHEMA_DIR, "openapi.json")
    os.replace(tmp_spec_path, final_spec_path)

    # 2. Client SDK
    sdk_code = generate_client_sdk(version)
    sdk_bytes = sdk_code.encode("utf-8")
    sdk_sha256 = hashlib.sha256(sdk_bytes).hexdigest()

    tmp_sdk_path = os.path.join(tmp_dir, f"client_sdk.py.{pid}")
    with open(tmp_sdk_path, "wb") as f:
        f.write(sdk_bytes)
        f.flush()
        os.fsync(f.fileno())
    final_sdk_path = os.path.join(SCHEMA_DIR, "client_sdk.py")
    os.replace(tmp_sdk_path, final_sdk_path)

    # 3. Active endpoints list
    active_endpoints = [
        {"path": "/health", "method": "GET"},
        {"path": "/api/v1/items", "method": "GET"},
        {"path": "/api/v1/items", "method": "POST"},
    ]
    if version.startswith("2."):
        active_endpoints.append({"path": "/api/v2/items", "method": "GET"})
        active_endpoints.append({"path": "/api/v2/items", "method": "POST"})

    # 4. Manifest Commit Transaction
    timestamp_ns = time.time_ns()
    manifest_data = {
        "contract_id": "mesh-contract-bus",
        "version": version,
        "sequence": sequence,
        "service": SERVICE_NAME,
        "timestamp_ns": timestamp_ns,
        "timestamp_iso": datetime.datetime.now(datetime.timezone.utc).isoformat(),
        "schema_file": "openapi.json",
        "schema_sha256": spec_sha256,
        "client_sdk_file": "client_sdk.py",
        "client_sdk_sha256": sdk_sha256,
        "active_endpoints": active_endpoints,
        "compatibility": {"min_consumer_version": "1.0.0"},
    }
    manifest_bytes = json.dumps(manifest_data, indent=2).encode("utf-8")

    tmp_manifest_path = os.path.join(tmp_dir, f"manifest.json.{pid}")
    with open(tmp_manifest_path, "wb") as f:
        f.write(manifest_bytes)
        f.flush()
        os.fsync(f.fileno())
    final_manifest_path = os.path.join(SCHEMA_DIR, "manifest.json")
    # Atomic transaction commit
    os.replace(tmp_manifest_path, final_manifest_path)

    print(
        f"[Producer] Published contract v{version} (seq={sequence}) to {SCHEMA_DIR}/manifest.json (sha256={spec_sha256[:8]})",
        flush=True,
    )
    return manifest_data


class ProducerRequestHandler(BaseHTTPRequestHandler):
    def log_message(self, format, *args):
        # Override to keep stdout clean
        sys.stdout.write(f"[HTTP] {self.address_string()} - {format % args}\n")
        sys.stdout.flush()

    def _send_json(self, status_code: int, data: Any):
        body = json.dumps(data, indent=2).encode("utf-8")
        self.send_response(status_code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        global CURRENT_VERSION, SEQUENCE_COUNTER, START_TIME
        path = self.path.split("?")[0]

        if path == "/health":
            uptime = time.time() - START_TIME
            self._send_json(
                200,
                {
                    "status": "healthy",
                    "service": SERVICE_NAME,
                    "version": CURRENT_VERSION,
                    "uptime_seconds": round(uptime, 2),
                    "manifest_sequence": SEQUENCE_COUNTER,
                },
            )
        elif path == "/api/v1/items":
            self._send_json(
                200,
                {
                    "version": "1.0.0",
                    "total": len(ITEMS_DB),
                    "items": ITEMS_DB,
                },
            )
        elif path == "/api/v2/items":
            if not CURRENT_VERSION.startswith("2."):
                self._send_json(
                    404,
                    {
                        "error": "Not Found",
                        "message": "Endpoint /api/v2/items requires contract version 2.0.0+",
                        "current_version": CURRENT_VERSION,
                    },
                )
                return

            v2_items = [
                {
                    **item,
                    "currency": "USD",
                    "in_stock": True,
                    "verified": True,
                    "v2_enhanced": True,
                }
                for item in ITEMS_DB
            ]
            self._send_json(
                200,
                {
                    "version": "2.0.0",
                    "total": len(v2_items),
                    "items": v2_items,
                    "meta": {
                        "contract": "mesh-contract-bus-v2",
                        "protocol": "ext4-direct",
                    },
                },
            )
        else:
            self._send_json(404, {"error": "Not Found", "path": path})

    def do_POST(self):
        global CURRENT_VERSION, SEQUENCE_COUNTER
        path = self.path.split("?")[0]

        content_length = int(self.headers.get("Content-Length", 0))
        post_data = self.rfile.read(content_length) if content_length > 0 else b"{}"

        try:
            req_json = json.loads(post_data.decode("utf-8")) if post_data else {}
        except Exception:
            req_json = {}

        if path == "/api/v1/items":
            new_id = f"item-{len(ITEMS_DB) + 1:03d}"
            name = req_json.get("name", f"Dynamic Item {new_id}")
            category = req_json.get("category", "general")
            price = float(req_json.get("price", 9.99))
            item = {"id": new_id, "name": name, "category": category, "price": price}
            ITEMS_DB.append(item)
            self._send_json(201, {"status": "created", "item": item})

        elif path == "/api/v2/items":
            if not CURRENT_VERSION.startswith("2."):
                self._send_json(
                    404,
                    {"error": "Endpoint not active in current contract version"},
                )
                return
            new_id = f"item-v2-{len(ITEMS_DB) + 1:03d}"
            item = {
                "id": new_id,
                "name": req_json.get("name", "v2 Item"),
                "category": req_json.get("category", "v2"),
                "price": float(req_json.get("price", 19.99)),
                "currency": req_json.get("currency", "USD"),
                "in_stock": True,
                "v2_enhanced": True,
            }
            ITEMS_DB.append(item)
            self._send_json(201, {"status": "created", "item": item})

        elif path == "/admin/contract/update":
            # Dynamic schema update trigger endpoint
            new_version = req_json.get("version", "2.0.0")
            CURRENT_VERSION = new_version
            SEQUENCE_COUNTER += 1

            manifest = publish_contract(CURRENT_VERSION, SEQUENCE_COUNTER)

            self._send_json(
                200,
                {
                    "status": "updated",
                    "version": CURRENT_VERSION,
                    "sequence": SEQUENCE_COUNTER,
                    "timestamp_ns": manifest["timestamp_ns"],
                    "timestamp_iso": manifest["timestamp_iso"],
                    "schema_sha256": manifest["schema_sha256"],
                    "active_endpoints": manifest["active_endpoints"],
                },
            )
        else:
            self._send_json(404, {"error": "Not Found", "path": path})


def main():
    print(f"[Producer] Starting service '{SERVICE_NAME}' on 0.0.0.0:{PORT}...", flush=True)

    # Publish initial v1 contract
    publish_contract(CURRENT_VERSION, SEQUENCE_COUNTER)

    server = HTTPServer(("0.0.0.0", PORT), ProducerRequestHandler)

    def shutdown_handler(signum, frame):
        print(f"[Producer] Received signal {signum}, shutting down...", flush=True)
        sys.exit(0)

    signal.signal(signal.SIGTERM, shutdown_handler)
    signal.signal(signal.SIGINT, shutdown_handler)

    print(f"[Producer] Serving HTTP on port {PORT}...", flush=True)
    server.serve_forever()


if __name__ == "__main__":
    main()
