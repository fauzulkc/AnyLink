<#
.SYNOPSIS
  End-to-end live runner for the AnyLink 6-service Shop Platform production showcase.
.DESCRIPTION
  Runs compose-to-mesh transpilation, round-trip Compose/K8s exports, live 6-container
  Docker boot, real Postgres + Redis + ext4 receipt E2E transactions, quick benchmark,
  clean teardown, and optional WSL 2 reverse-sandbox proof.
#>
param(
    [string]$AnyLinkExe = "G:\anylink-target\showcase\release\anylink.exe",
    [string]$WorkDir = "G:\anylink-showcase\shop-platform",
    [string]$WslSandboxParent = "G:\anylink-showcase\wsl-sandbox-test",
    [switch]$KeepRunning,
    [switch]$SkipWslSandbox
)

$ErrorActionPreference = "Stop"

if (-not (Test-Path $AnyLinkExe)) {
    throw "anylink.exe not found at $AnyLinkExe. Build with: `$env:CARGO_INCREMENTAL='0'; `$env:CARGO_TARGET_DIR='G:\anylink-target\showcase'; cargo build --release -p anylink-cli"
}

Write-Host "==> Checking Docker Engine..." -ForegroundColor Cyan
docker info --format '{{.ServerVersion}} | {{.OperatingSystem}}' | Out-Host
if ($LASTEXITCODE -ne 0) { throw "Docker Desktop is not running." }

$BlueprintDir = $PSScriptRoot
if ((Resolve-Path $BlueprintDir).Path -ne $WorkDir) {
    Write-Host "==> Copying blueprint from $BlueprintDir -> $WorkDir" -ForegroundColor Cyan
    New-Item -ItemType Directory -Force -Path $WorkDir | Out-Null
    Copy-Item -Recurse -Force (Join-Path $BlueprintDir "*") $WorkDir
}

Push-Location $WorkDir
try {
    Write-Host "==> [1/6] Transpiling docker-compose.yml -> mesh.json (--link-host)..." -ForegroundColor Cyan
    & $AnyLinkExe transpile compose-to-mesh -i docker-compose.yml -o mesh.transpiled.json --link-host
    # Normalize transpiler depends_on map -> list until anylink-mesh accepts both shapes
    python -c "import json; m=json.load(open('mesh.transpiled.json')); [s.__setitem__('depends_on', sorted(s['depends_on'])) for s in m.get('services',{}).values() if isinstance(s.get('depends_on'), dict)]; json.dump(m, open('mesh.json','w'), indent=2)"

    Write-Host "==> [2/6] Round-trip Compose/K8s exports..." -ForegroundColor Cyan
    & $AnyLinkExe transpile mesh-to-k8s -i mesh.json -o exported-k8s.yaml
    & $AnyLinkExe transpile mesh-to-compose -i mesh.json -o exported-compose.yml
    & $AnyLinkExe transpile k8s-to-mesh -i k8s-production.yaml -o k8s-mesh.json

    Write-Host "==> [3/6] Booting 6-service mesh..." -ForegroundColor Cyan
    $bootSw = [System.Diagnostics.Stopwatch]::StartNew()
    $upOut = & $AnyLinkExe mesh up --file (Join-Path $WorkDir "mesh.json") --json
    $bootSw.Stop()
    Write-Host "Booted in $([math]::Round($bootSw.Elapsed.TotalSeconds, 3))s"
    $upOut | Out-Host

    Write-Host "==> Waiting for api-gateway, analytics-service, and frontend-web health..." -ForegroundColor Cyan
    $ready = $false
    for ($i = 0; $i -lt 90; $i++) {
        try {
            $gw = Invoke-RestMethod -Uri "http://127.0.0.1:18080/health" -TimeoutSec 2
            $an = Invoke-RestMethod -Uri "http://127.0.0.1:18081/health" -TimeoutSec 2
            $fe = Invoke-WebRequest -Uri "http://127.0.0.1:18082/health" -TimeoutSec 2 -UseBasicParsing
            if ($gw.status -eq "ok" -and $an.status -eq "ok" -and $fe.StatusCode -eq 200) {
                $ready = $true
                break
            }
        } catch {
            Start-Sleep -Seconds 1
        }
    }
    if (-not $ready) { throw "Timed out waiting for shop-platform HTTP services to become healthy." }

    Write-Host "==> [4/6] Running 3 real E2E orders (HTTP -> Postgres -> Redis -> Worker -> ext4 Receipts -> Analytics)..." -ForegroundColor Cyan
    $orders = @(
        @{ customer = "Ada Lovelace"; item = "NVMe Dev Kit"; quantity = 2; unit_price = 149.50 },
        @{ customer = "Grace Hopper"; item = "Edge Cluster Node"; quantity = 1; unit_price = 499.00 },
        @{ customer = "Alan Turing"; item = "Fiber Bridge Adapter"; quantity = 3; unit_price = 75.00 }
    )
    foreach ($o in $orders) {
        $resp = Invoke-RestMethod -Method Post -Uri "http://127.0.0.1:18080/orders" `
            -ContentType "application/json" -Body ($o | ConvertTo-Json)
        Write-Host ("  Accepted order #{0} ({1} x {2}, ingest={3}ms)" -f $resp.order.id, $o.quantity, $o.item, $resp.ingest_latency_ms)
    }

    Start-Sleep -Seconds 3
    $stats = Invoke-RestMethod -Uri "http://127.0.0.1:18081/stats"
    $stats | ConvertTo-Json -Depth 6 | Out-Host
    if ($stats.fulfilled_orders -ne 3) { throw "Expected 3 fulfilled orders, got $($stats.fulfilled_orders)" }

    Write-Host "==> [5/6] Running quick benchmark..." -ForegroundColor Cyan
    & $AnyLinkExe mesh benchmark --file (Join-Path $WorkDir "mesh.json") --quick --output (Join-Path $WorkDir "BENCHMARK_REPORT.json") --json | Out-Host

    if (-not $KeepRunning) {
        Write-Host "==> [6/6] Tearing down mesh cleanly..." -ForegroundColor Cyan
        & $AnyLinkExe mesh down --file (Join-Path $WorkDir "mesh.json") --json | Out-Host
    } else {
        Write-Host "==> Mesh left running! Open http://127.0.0.1:18082" -ForegroundColor Green
    }
} finally {
    Pop-Location
}

if (-not $SkipWslSandbox) {
    Write-Host "==> Running WSL 2 reverse-sandbox proof on $WslSandboxParent..." -ForegroundColor Cyan
    New-Item -ItemType Directory -Force -Path $WslSandboxParent | Out-Null
    & $AnyLinkExe sandbox create --name showcase-box --image alpine:latest --parent $WslSandboxParent --json | Out-Host
    $hostFile = Join-Path $WslSandboxParent "showcase-box\host_proof.txt"
    "hello-from-windows-ntfs-g-drive" | Set-Content -Path $hostFile -Encoding utf8
    & $AnyLinkExe sandbox exec showcase-box -- cat /workspace/host_proof.txt | Out-Host
    & $AnyLinkExe sandbox status showcase-box --json | Out-Host
    & $AnyLinkExe sandbox heal showcase-box --json | Out-Host
    & $AnyLinkExe sandbox teardown showcase-box --json | Out-Host
}
