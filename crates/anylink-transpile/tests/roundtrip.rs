use std::collections::BTreeMap;
use std::path::PathBuf;

use anylink_transpile::{
    BuildSpec, ComposeBuild, ComposeDependsOn, ComposeEnv, ComposePortEntry,
    ComposeServiceNetworks, HealthcheckTest, ManifestTranspiler, MeshManifest, parse_k8s_cpu,
    parse_k8s_memory,
};
use serde::Deserialize;
use serde_yaml_ng::Value as YamlValue;

const FULL_STACK_COMPOSE: &str = r#"
name: ecommerce_stack
x-common-meta:
  owner: platform-team
  tier: dev

services:
  postgres:
    image: postgres:16-alpine
    container_name: stack-postgres
    restart: unless-stopped
    environment:
      - POSTGRES_DB=${DB_NAME:-shop}
      - POSTGRES_USER=postgres
      - POSTGRES_PASSWORD=${DB_PASS:-secret}
    ports:
      - "5432:5432"
    volumes:
      - pg_data:/var/lib/postgresql/data:rw
      - ./init.sql:/docker-entrypoint-initdb.d/init.sql:ro
    networks:
      - backend
    healthcheck:
      test: ["CMD-SHELL", "pg_isready -U postgres"]
      interval: 10s
      timeout: 5s
      retries: 5
      start_period: 15s
    deploy:
      resources:
        limits:
          cpus: "1.5"
          memory: 1Gi
          pids: 128
    labels:
      com.example.role: database
    x-custom-pg: enabled

  redis:
    image: redis:7-alpine
    restart: always
    ports:
      - 6379
    volumes:
      - redis_data:/data
    networks:
      backend:
        aliases:
          - cache.internal
    cpus: 0.5
    mem_limit: 256M
    pids_limit: 64
    healthcheck:
      test: "redis-cli ping"
      interval: 5s
      retries: 3

  api:
    build:
      context: ./api
      dockerfile: Dockerfile.dev
      target: runtime
      args:
        PYTHON_VERSION: "3.12"
      cache_from:
        - ghcr.io/example/api:cache
    command: python -u server.py --port 8000
    working_dir: /app
    env_file:
      - api.env
      - path: optional.env
        required: false
    environment:
      ENV: dev
      PORT: "8000"
      DB_HOST: postgres
    ports:
      - target: 8000
        published: 8000
        host_ip: "127.0.0.1"
        protocol: tcp
    volumes:
      - ./api_src:/app/src
      - type: bind
        source: ./api_config
        target: /etc/api
        read_only: true
      - type: volume
        source: shared_contracts
        target: /shared/contracts
    depends_on:
      postgres:
        condition: service_healthy
        restart: true
      redis:
        condition: service_started
    networks:
      - backend
      - frontend
    cap_add:
      - NET_BIND_SERVICE
    deploy:
      resources:
        limits:
          cpus: "1.0"
          memory: 512M
          pids: 96
        reservations:
          memory: 128M

  web:
    build: ./web
    image: nginx:1.27-alpine
    ports:
      - "127.0.0.1:8080:80"
    volumes:
      - ./web_dist:/usr/share/nginx/html:ro
    depends_on:
      - api
    networks:
      - frontend
    restart: on-failure

volumes:
  pg_data:
    driver: local
    driver_opts:
      type: none
  redis_data: {}
  shared_contracts: {}

networks:
  backend:
    driver: bridge
    labels:
      tier: data
  frontend:
    driver: bridge
"#;

const MULTI_DOC_K8S: &str = r#"
apiVersion: v1
kind: ConfigMap
metadata:
  name: api-config
data:
  LOG_LEVEL: debug
  FEATURE_FLAG: "true"
  DB_NAME: payments_db
---
apiVersion: v1
kind: Secret
metadata:
  name: api-secrets
type: Opaque
data:
  # base64("super_secret_token")
  API_TOKEN: c3VwZXJfc2VjcmV0X3Rva2Vu
stringData:
  STRIPE_KEY: test_key_123
---
apiVersion: apps/v1
kind: Deployment
metadata:
  name: payment-service
  labels:
    app: payment
spec:
  replicas: 2
  selector:
    matchLabels:
      app: payment
  template:
    metadata:
      labels:
        app: payment
    spec:
      containers:
        - name: payment
          image: python:3.12-alpine
          command: ["python3", "main.py"]
          args: ["--workers", "2"]
          workingDir: /srv/payment
          envFrom:
            - configMapRef:
                name: api-config
              prefix: CFG_
            - secretRef:
                name: api-secrets
          env:
            - name: DIRECT_VAR
              value: hello
            - name: DB_NAME
              valueFrom:
                configMapKeyRef:
                  name: api-config
                  key: DB_NAME
            - name: TOKEN_OVERRIDE
              valueFrom:
                secretKeyRef:
                  name: api-secrets
                  key: API_TOKEN
          resources:
            limits:
              cpu: "750m"
              memory: "384Mi"
            requests:
              cpu: "250m"
              memory: "128Mi"
          volumeMounts:
            - name: ledger-vol
              mountPath: /data/ledger
            - name: config-vol
              mountPath: /etc/config
              readOnly: true
          livenessProbe:
            httpGet:
              path: /healthz
              port: 9000
      volumes:
        - name: ledger-vol
          persistentVolumeClaim:
            claimName: ledger-pvc
        - name: config-vol
          configMap:
            name: api-config
---
apiVersion: v1
kind: Service
metadata:
  name: payment-svc
spec:
  selector:
    app: payment
  ports:
    - port: 9000
      targetPort: 9000
---
apiVersion: v1
kind: Pod
metadata:
  name: worker-pod
spec:
  containers:
    - name: worker
      image: busybox:1.36
      command: ["sh", "-c", "sleep 3600"]
      ports:
        - containerPort: 9100
      resources:
        requests:
          cpu: "500m"
          memory: "1Gi"
"#;

#[test]
fn compose_full_stack_to_mesh_and_lossless_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join(".env"),
        "DB_NAME=prod_shop\nDB_PASS=pw123\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("api.env"),
        "FROM_ENV_FILE=yes\nENV=from_file\n",
    )
    .unwrap();

    let transpiler = ManifestTranspiler::new()
        .optimize_volumes(true)
        .link_host(true);
    let mesh = transpiler
        .compose_to_mesh_with_base_dir(FULL_STACK_COMPOSE, "ecommerce", Some(dir.path()))
        .unwrap();

    assert_eq!(mesh.effective_name(), "ecommerce_stack");
    assert_eq!(mesh.services.len(), 4);

    // CRITICAL: Must NOT hardcode colliding 172.28.0.0/16 subnet!
    assert_eq!(mesh.network.subnet, None);
    for net in mesh.networks.values() {
        assert_eq!(net.subnet, None);
    }

    // Postgres assertions
    let pg = &mesh.services["postgres"];
    assert_eq!(pg.container_name.as_deref(), Some("stack-postgres"));
    assert!(
        pg.command.is_empty(),
        "omitted Compose command must stay empty so image CMD runs"
    );
    assert_eq!(pg.cpus, 1.5);
    assert_eq!(pg.memory, "1024m");
    assert_eq!(pg.pids_limit, 128);
    assert_eq!(pg.restart.as_deref(), Some("unless-stopped"));
    assert_eq!(pg.environment["POSTGRES_DB"], "prod_shop");
    assert_eq!(pg.environment["POSTGRES_PASSWORD"], "pw123");
    assert!(
        pg.volumes
            .iter()
            .any(|v| v == "pg_data:/var/lib/postgresql/data:rw")
    );
    assert!(
        pg.volumes
            .iter()
            .any(|v| v == "postgres_data_vol:/docker-entrypoint-initdb.d/init.sql:ro")
    );
    assert_eq!(pg.host_links.len(), 1);
    assert_eq!(pg.host_links[0].source, "./init.sql");
    assert!(pg.host_links[0].read_only);
    let hc = pg.healthcheck.as_ref().unwrap();
    assert_eq!(
        hc.test,
        Some(HealthcheckTest::Args(vec![
            "CMD-SHELL".into(),
            "pg_isready -U postgres".into()
        ]))
    );
    assert_eq!(hc.interval.as_deref(), Some("10s"));

    // Redis assertions (top-level cpus/mem_limit/pids_limit + bare port + map networks)
    let redis = &mesh.services["redis"];
    assert_eq!(redis.cpus, 0.5);
    assert_eq!(redis.memory, "256m");
    assert_eq!(redis.pids_limit, 64);
    assert_eq!(redis.ports, vec!["6379"]);
    assert_eq!(redis.networks, vec!["backend"]);
    assert_eq!(
        redis.healthcheck.as_ref().unwrap().test,
        Some(HealthcheckTest::Command("redis-cli ping".into()))
    );

    // API assertions (detailed build, env_file precedence, long port, long bind + volume, depends_on map)
    let api = &mesh.services["api"];
    assert_eq!(api.image, None);
    match api.build.as_ref().unwrap() {
        BuildSpec::Detailed {
            context,
            dockerfile,
            target,
            extra,
            ..
        } => {
            assert_eq!(context.as_deref(), Some("./api"));
            assert_eq!(dockerfile.as_deref(), Some("Dockerfile.dev"));
            assert_eq!(target.as_deref(), Some("runtime"));
            assert!(extra.contains_key("cache_from"));
        }
        other => panic!("expected detailed build, got {other:?}"),
    }
    // env_file loaded, explicit environment overrides ENV.
    assert_eq!(api.environment["FROM_ENV_FILE"], "yes");
    assert_eq!(api.environment["ENV"], "dev");
    assert_eq!(api.ports, vec!["127.0.0.1:8000:8000"]);
    assert_eq!(api.workdir, "/app");
    // Two distinct bind mounts -> two distinct ext4 named volumes + 2 host_links.
    assert!(api.volumes.iter().any(|v| v == "api_data_vol:/app/src:rw"));
    assert!(
        api.volumes
            .iter()
            .any(|v| v == "api_etc_api_vol:/etc/api:ro")
    );
    assert!(
        api.volumes
            .iter()
            .any(|v| v == "shared_contracts:/shared/contracts:rw")
    );
    assert_eq!(api.host_links.len(), 2);
    assert_eq!(
        api.depends_on["postgres"].condition.as_deref(),
        Some("service_healthy")
    );
    assert_eq!(api.depends_on["postgres"].restart, Some(true));
    assert_eq!(
        api.depends_on["redis"].condition.as_deref(),
        Some("service_started")
    );

    // Web assertions (string build, list depends_on)
    let web = &mesh.services["web"];
    assert_eq!(web.build, Some(BuildSpec::Context("./web".into())));
    assert!(web.depends_on.contains_key("api"));
    assert_eq!(web.restart.as_deref(), Some("on-failure"));

    // Serialize mesh.json -> deserialize -> export Compose YAML -> parse ComposeFile.
    let mesh_json = serde_json::to_string_pretty(&mesh).unwrap();
    let mesh_reloaded: MeshManifest = serde_json::from_str(&mesh_json).unwrap();
    let exported_yaml = transpiler.mesh_to_compose_yaml(&mesh_reloaded).unwrap();
    let exported: anylink_transpile::ComposeFile = serde_yaml_ng::from_str(&exported_yaml).unwrap();

    // Lossless root extension preserved.
    assert!(exported.extra.contains_key("x-common-meta"));
    assert_eq!(
        exported.extra["x-common-meta"]["owner"].as_str(),
        Some("platform-team")
    );

    // Lossless service extras preserved.
    let pg_exp = &exported.services["postgres"];
    assert_eq!(pg_exp.extra["x-custom-pg"].as_str(), Some("enabled"));
    assert_eq!(
        pg_exp.extra["labels"]["com.example.role"].as_str(),
        Some("database")
    );
    assert!(pg_exp.extra.contains_key("x-anylink-host-links"));

    // Lossless network extras & NO colliding subnet added.
    let backend_net = exported.networks["backend"].as_ref().unwrap();
    assert!(backend_net.ipam.is_none());
    assert_eq!(backend_net.extra["labels"]["tier"].as_str(), Some("data"));

    // Lossless volume driver_opts preserved.
    let pg_vol = exported.volumes["pg_data"].as_ref().unwrap();
    assert!(pg_vol.extra.contains_key("driver_opts"));

    // Lossless deploy.resources.reservations preserved.
    let api_exp = &exported.services["api"];
    assert!(matches!(api_exp.build, Some(ComposeBuild::Detailed { .. })));
    assert!(matches!(api_exp.depends_on, Some(ComposeDependsOn::Map(_))));
    assert!(
        api_exp
            .deploy
            .as_ref()
            .unwrap()
            .resources
            .as_ref()
            .unwrap()
            .extra
            .contains_key("reservations")
    );
    assert!(api_exp.extra.contains_key("cap_add"));
    assert!(matches!(
        exported.services["redis"].networks,
        Some(ComposeServiceNetworks::Map(_))
    ));
    assert!(matches!(
        exported.services["web"].depends_on,
        Some(ComposeDependsOn::List(_))
    ));
    assert!(matches!(
        exported.services["web"].build,
        Some(ComposeBuild::Context(_))
    ));
    assert!(matches!(
        exported.services["api"].ports[0],
        ComposePortEntry::Short(_)
    ));
    assert!(matches!(
        exported.services["api"].environment,
        Some(ComposeEnv::Map(_))
    ));
}

#[test]
fn compose_no_optimize_preserves_host_bind_mounts() {
    let yaml = r#"
services:
  app:
    image: python:3.12-alpine
    volumes:
      - ./src:/workspace:rw
      - type: bind
        source: ./cfg
        target: /etc/cfg
        read_only: true
      - named_vol:/data
"#;
    let transpiler = ManifestTranspiler::new()
        .optimize_volumes(false)
        .link_host(true);
    let mesh = transpiler.compose_to_mesh(yaml, "no_opt").unwrap();
    let app = &mesh.services["app"];
    assert!(app.volumes.contains(&"./src:/workspace:rw".to_string()));
    assert!(app.volumes.contains(&"./cfg:/etc/cfg:ro".to_string()));
    assert!(app.volumes.contains(&"named_vol:/data:rw".to_string()));
    assert!(app.host_links.is_empty());
    assert_eq!(mesh.shared_volumes.len(), 1);
    assert_eq!(mesh.shared_volumes[0].name, "named_vol");
}

#[test]
fn compose_preserves_explicit_subnet_when_configured() {
    let yaml = r#"
services:
  app:
    image: alpine
networks:
  custom:
    driver: bridge
    ipam:
      config:
        - subnet: 10.77.0.0/24
"#;
    let transpiler = ManifestTranspiler::new();
    let mesh = transpiler.compose_to_mesh(yaml, "explicit_net").unwrap();
    assert_eq!(mesh.network.subnet.as_deref(), Some("10.77.0.0/24"));
    let exported = transpiler.mesh_to_compose(&mesh).unwrap();
    assert!(exported.networks["custom"].as_ref().unwrap().ipam.is_some());
}

#[test]
fn kubernetes_multidoc_ingestion_and_export_roundtrip() {
    let transpiler = ManifestTranspiler::new();
    let mesh = transpiler
        .kubernetes_to_mesh(MULTI_DOC_K8S, "payments")
        .unwrap();

    // No hardcoded colliding 172.30.0.0/16 subnet.
    assert_eq!(mesh.network.subnet, None);
    assert_eq!(mesh.services.len(), 2);

    let payment = &mesh.services["payment"];
    assert_eq!(payment.cpus, 0.75);
    assert_eq!(payment.memory, "384m");
    assert_eq!(payment.workdir, "/srv/payment");
    assert_eq!(
        payment.command,
        vec!["python3", "main.py", "--workers", "2"]
    );
    // envFrom ConfigMap with prefix
    assert_eq!(payment.environment["CFG_LOG_LEVEL"], "debug");
    assert_eq!(payment.environment["CFG_FEATURE_FLAG"], "true");
    // envFrom Secret (base64 decoded + stringData)
    assert_eq!(payment.environment["API_TOKEN"], "super_secret_token");
    assert_eq!(payment.environment["STRIPE_KEY"], "test_key_123");
    // env value + configMapKeyRef + secretKeyRef
    assert_eq!(payment.environment["DIRECT_VAR"], "hello");
    assert_eq!(payment.environment["DB_NAME"], "payments_db");
    assert_eq!(payment.environment["TOKEN_OVERRIDE"], "super_secret_token");
    // Service matched via selector labels!
    assert_eq!(payment.ports, vec!["9000:9000"]);
    // VolumeMounts with readOnly
    assert!(
        payment
            .volumes
            .contains(&"ledger-vol:/data/ledger:rw".to_string())
    );
    assert!(
        payment
            .volumes
            .contains(&"config-vol:/etc/config:ro".to_string())
    );

    // Pod extraction fallback to requests + containerPort
    let worker = &mesh.services["worker"];
    assert_eq!(worker.cpus, 0.5);
    assert_eq!(worker.memory, "1024m");
    assert_eq!(worker.ports, vec!["9100:9100"]);

    // Export back to multi-doc K8s YAML.
    let k8s_yaml = transpiler.mesh_to_kubernetes_yaml(&mesh).unwrap();
    let mut parsed_docs = Vec::new();
    for doc in serde_yaml_ng::Deserializer::from_str(&k8s_yaml) {
        parsed_docs.push(YamlValue::deserialize(doc).unwrap());
    }
    assert_eq!(parsed_docs.len(), 4); // 2 Deployments + 2 Services

    let payment_dep = parsed_docs
        .iter()
        .find(|d| d["kind"] == "Deployment" && d["metadata"]["name"] == "payment")
        .expect("payment Deployment missing");
    assert_eq!(payment_dep["spec"]["replicas"].as_u64(), Some(2));
    let c = &payment_dep["spec"]["template"]["spec"]["containers"][0];
    assert_eq!(c["resources"]["limits"]["cpu"].as_str(), Some("0.75"));
    assert_eq!(c["resources"]["limits"]["memory"].as_str(), Some("384Mi"));
    assert_eq!(c["resources"]["requests"]["cpu"].as_str(), Some("250m"));
    assert_eq!(
        c["livenessProbe"]["httpGet"]["path"].as_str(),
        Some("/healthz")
    );
    // Original PVC volume definition restored losslessly.
    let pvols = payment_dep["spec"]["template"]["spec"]["volumes"]
        .as_sequence()
        .unwrap();
    assert!(
        pvols.iter().any(|v| v["name"] == "ledger-vol"
            && v["persistentVolumeClaim"]["claimName"] == "ledger-pvc")
    );

    let payment_svc = parsed_docs
        .iter()
        .find(|d| d["kind"] == "Service" && d["metadata"]["name"] == "payment")
        .expect("payment Service missing");
    assert_eq!(payment_svc["spec"]["ports"][0]["port"].as_u64(), Some(9000));
}

#[test]
fn loads_existing_repo_multi_agent_mesh_json_and_exports_both() {
    let manifest_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("test_projects")
        .join("multi_agent_mesh")
        .join("mesh.json");
    let raw = std::fs::read_to_string(&manifest_path).unwrap();
    let mesh: MeshManifest = serde_json::from_str(&raw).unwrap();

    assert_eq!(mesh.effective_name(), "multi_agent_mesh");
    assert!(mesh.services.contains_key("producer"));
    assert!(mesh.services.contains_key("consumer"));
    assert_eq!(mesh.services["producer"].environment["ROLE"], "producer");
    assert!(mesh.all_volumes().contains_key("mesh_contracts"));

    let transpiler = ManifestTranspiler::new();
    let compose = transpiler.mesh_to_compose(&mesh).unwrap();
    assert_eq!(compose.services.len(), 2);
    assert!(compose.volumes.contains_key("mesh_contracts"));
    assert_eq!(
        compose.services["producer"].working_dir.as_deref(),
        Some("/app")
    );
    assert_eq!(
        compose.services["consumer"].working_dir.as_deref(),
        Some("/app")
    );

    // Round-trip mesh -> compose -> mesh preserves native workdir ("/app").
    let compose_yaml = transpiler.mesh_to_compose_yaml(&mesh).unwrap();
    let mesh_rt = transpiler
        .compose_to_mesh(&compose_yaml, "multi_agent_mesh")
        .unwrap();
    assert_eq!(mesh_rt.services["producer"].workdir, "/app");
    assert_eq!(mesh_rt.services["consumer"].workdir, "/app");

    let k8s_docs = transpiler.mesh_to_kubernetes(&mesh).unwrap();
    // 2 Deployments + 1 Service (producer exposes 127.0.0.1:8000:8000)
    assert_eq!(k8s_docs.len(), 3);
    let svc = k8s_docs
        .iter()
        .find(|d| d["kind"] == "Service")
        .expect("producer Service missing");
    assert_eq!(svc["spec"]["ports"][0]["port"].as_u64(), Some(8000));
    assert_eq!(svc["spec"]["ports"][0]["targetPort"].as_u64(), Some(8000));
}

#[test]
fn python_transpiler_contract_parity() {
    assert_eq!(parse_k8s_cpu("500m").unwrap(), 0.5);
    assert_eq!(parse_k8s_cpu("250m").unwrap(), 0.25);
    assert_eq!(parse_k8s_cpu("1.5").unwrap(), 1.5);
    assert_eq!(parse_k8s_cpu("2").unwrap(), 2.0);
    assert_eq!(parse_k8s_memory("256Mi"), "256m");
    assert_eq!(parse_k8s_memory("1Gi"), "1024m");
    assert_eq!(parse_k8s_memory("512M"), "512m");
    assert_eq!(parse_k8s_memory("512m"), "512m");

    let compose_yaml = r#"
name: ecommerce_stack
services:
  api:
    container_name: ecommerce-api
    image: python:3.12-alpine
    command: python server.py
    ports: ["8000:8000"]
    environment:
      ENV: dev
      PORT: "8000"
    volumes:
      - "./api_src:/workspace/src"
      - "shared_contracts:/shared/contracts:rw"
    deploy:
      resources:
        limits:
          cpus: "1.5"
          memory: "512M"
          pids: 64
  cache:
    image: redis:alpine
    ports: ["6379:6379"]
    volumes:
      - "redis_data:/data"
volumes:
  shared_contracts: {}
  redis_data: {}
"#;
    let transpiler = ManifestTranspiler::new();
    let mesh = transpiler
        .compose_to_mesh(compose_yaml, "ecommerce")
        .unwrap();
    let api = &mesh.services["api"];
    assert_eq!(api.cpus, 1.5);
    assert_eq!(api.memory, "512m");
    assert_eq!(api.pids_limit, 64);
    assert_eq!(api.environment["ENV"], "dev");
    assert!(api.ports.contains(&"8000:8000".to_string()));
    assert!(api.volumes.iter().any(|v| v.starts_with("api_data_vol:")));
    assert!(
        api.volumes
            .iter()
            .any(|v| v.starts_with("shared_contracts:"))
    );
    let shared_names: BTreeMap<_, _> = mesh
        .shared_volumes
        .iter()
        .map(|v| (v.name.as_str(), true))
        .collect();
    assert!(shared_names.contains_key("api_data_vol"));
    assert!(shared_names.contains_key("shared_contracts"));
    assert!(shared_names.contains_key("redis_data"));
}

#[test]
fn file_io_roundtrip_helpers_work() {
    let dir = tempfile::tempdir().unwrap();
    let compose_in = dir.path().join("docker-compose.yml");
    let mesh_out = dir.path().join("out/mesh.json");
    let compose_out = dir.path().join("out/exported-compose.yml");
    let k8s_out = dir.path().join("out/kubernetes.yaml");

    std::fs::write(
        &compose_in,
        "services:\n  auth:\n    image: python:3.12-alpine\n    ports: ['8080:8080']\n    volumes: ['tokens_vol:/tokens:rw']\n    environment:\n      JWT_SECRET: xyz\n    deploy:\n      resources:\n        limits:\n          cpus: '0.5'\n          memory: 256M\n",
    )
    .unwrap();

    let transpiler = ManifestTranspiler::new();
    let mesh = transpiler
        .transpile_compose_file_to_mesh(&compose_in, &mesh_out)
        .unwrap();
    assert_eq!(mesh.services.len(), 1);
    assert!(mesh_out.exists());

    let exported_compose = transpiler
        .export_mesh_file_to_compose(&mesh_out, &compose_out)
        .unwrap();
    assert!(exported_compose.services.contains_key("auth"));
    assert!(compose_out.exists());

    let k8s_docs = transpiler
        .export_mesh_file_to_k8s(&mesh_out, &k8s_out)
        .unwrap();
    assert_eq!(k8s_docs.len(), 2);
    assert!(k8s_out.exists());
}
