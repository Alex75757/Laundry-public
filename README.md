# laundry-stats

Self-service laundry statistics service. Accepts events from controllers over MQTT (TLS + password), stores them in a partitioned PostgreSQL table, and exposes aggregates over HTTP with JWT authentication (RS256, httpOnly cookie), CSRF protection, and Prometheus metrics.

## Architecture

```
┌─────────────┐   MQTT/TLS    ┌──────────────┐    SQL     ┌──────────────┐
│ Controllers │ ────────────► │ Mosquitto    │ ─────────► │ laundry-stats│
│ (washers)   │   :8883       │ (broker)     │            │ (Rust/axum)  │
└─────────────┘               └──────────────┘            └──────┬───────┘
                                                                  │
                                          ┌───────────────────────┼───────────────┐
                                          ▼                       ▼               ▼
                                   ┌─────────────┐        ┌─────────────┐  ┌───────────┐
                                   │ PostgreSQL  │        │ HTTP :8080  │  │ /metrics  │
                                   │ + pg_partman│        │ (JWT RS256) │  │ Prometheus│
                                   │ + pg_cron   │        └─────────────┘  └───────────┘
                                   └─────────────┘
```

- **MQTT listener**: subscribed to `laundry/+/events`, validates `ts` (max +1h future, max 30d past), writes idempotently (`ON CONFLICT (event_id, ts) DO NOTHING`), updates `machine_last_seen`.
- **PostgreSQL**: `machine_events` partitioned monthly via `pg_partman`; `pg_cron` calls `run_maintenance_proc()` daily.
- **HTTP (axum)**: `/health`, `/readyz`, `/auth/login`, `/auth/logout`, `/auth/me`, `/auth/register`, `/api/machines`, `/stats/*`, `/metrics`.
- **JWT**: RS256, private key for issuing, public key for verification. Delivered as `httpOnly` cookie.
- **CSRF**: double-submit cookie (`csrf_token` is not `httpOnly`; frontend sends it in `X-CSRF-Token`).
- **Rate limiting**: `tower-governor` on `/auth/*` (burst 2, 4/sec).
- **Metrics**: `axum-prometheus` for HTTP, `metrics` for MQTT/DB.
- **Frontend**: Vue 3 SPA (Composition API) built with Vite, served by axum from `frontend/dist`.

## Requirements

- Docker Engine 20.10+
- Docker Compose v2
- OpenSSL (for keys and certificates)
- Free ports: `5432` (PostgreSQL), `8883` (MQTT), `8080` (HTTP)

## Installation (from scratch)

### Step 1. Clone the repository

```bash
git clone <repo-url> laundry-stats
cd laundry-stats
```

### Step 2. Create `.env`

```bash
cp .env.example .env
```

Edit `.env`, set at least:

```env
POSTGRES_PASSWORD=<strong-password>
MQTT_PASSWORD=<strong-broker-password>
ADMIN_REGISTRATION_KEY=<long-random-string>
```

Generate random strings with:

```bash
openssl rand -base64 48
```

> **Important:** do not keep default values. `JWT_SECRET` is no longer used — it was replaced by RSA keys (Step 4).

### Step 3. Generate Mosquitto certificates (TLS)

```bash
mkdir -p mosquitto/certs && cd mosquitto/certs

# CA (self-signed, for internal network)
MSYS_NO_PATHCONV=1 openssl req -new -x509 -days 3650 -extensions v3_ca \
  -keyout ca.key -out ca.crt -subj "/CN=Laundry-CA"

# Server key
openssl genrsa -out server.key 2048

# CSR with SAN (required by rustls — it checks SAN, not CN)
MSYS_NO_PATHCONV=1 openssl req -new -out server.csr -key server.key \
  -subj "/CN=mosquitto" \
  -addext "subjectAltName=DNS:mosquitto,DNS:localhost"

# Sign server certificate with our CA
echo "subjectAltName=DNS:mosquitto,DNS:localhost" > san.cnf
openssl x509 -req -in server.csr -CA ca.crt -CAkey ca.key \
  -CAcreateserial -out server.crt -days 3650 \
  -extfile san.cnf

cd ../..
```

Verify SAN is present:

```bash
openssl x509 -in mosquitto/certs/server.crt -text -noout | grep -A1 "Subject Alternative Name"
# Expected: DNS:mosquitto, DNS:localhost
```

### Step 4. Generate RSA keys for JWT (RS256)

```bash
mkdir -p keys

# Private key (PKCS#8, 2048 bit) — only for issuing tokens
openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 \
  -out keys/jwt_private.pem

# Public key — for verifying tokens
openssl rsa -in keys/jwt_private.pem -pubout -out keys/jwt_public.pem
```

Verify the keys:

```bash
openssl rsa -in keys/jwt_private.pem -check
# Expected: RSA key ok
```

> **Important:** `keys/jwt_private.pem` is a secret. Do not commit `keys/` to git. Add to `.gitignore`:
> ```
> keys/
> mosquitto/certs/*.key
> mosquitto/config/passwd
> .env
> ```

### Step 5. Create Mosquitto password file

```bash
MSYS_NO_PATHCONV=1 docker run --rm -it \
  -v $(pwd)/mosquitto/config:/mosquitto/config \
  eclipse-mosquitto:2 \
  mosquitto_passwd -c /mosquitto/config/passwd laundry-client
```

Enter `MQTT_PASSWORD` from `.env` (the same value).

### Step 6. Create `mosquitto.conf`

File `mosquitto/config/mosquitto.conf`:

```conf
allow_anonymous false
password_file /mosquitto/config/passwd

listener 8883
cafile /mosquitto/certs/ca.crt
certfile /mosquitto/certs/server.crt
keyfile /mosquitto/certs/server.key
tls_version tlsv1.2
```

### Step 7. Start the stack

```bash
docker compose up -d --build
```

Startup order:
1. `postgres` → waits for `healthy`.
2. `mosquitto` → starts.
3. `migrate` → applies migrations, exits with code 0.
4. `app` → starts after `migrate` completes successfully.

Check statuses:

```bash
docker compose ps
```

Expected:
- `postgres` — `healthy`
- `mosquitto` — `running`
- `migrate` — `exited (0)`
- `app` — `running`, `healthy`

If `app` does not start — inspect logs:

```bash
docker compose logs migrate
docker compose logs app
```

### Step 8. Create the first administrator

Public registration creates only `viewer`. For an admin you need the `X-Admin-Key` header with the `ADMIN_REGISTRATION_KEY` value from `.env`.

```bash
curl -X POST http://localhost:8080/auth/register \
  -H 'Content-Type: application/json' \
  -H "X-Admin-Key: $(grep ADMIN_REGISTRATION_KEY .env | cut -d= -f2)" \
  -d '{"username":"admin","password":"strongpass123","role":"admin"}'
```

Expected response:

```json
{"id":"...","username":"admin","role":"admin"}
```

### Step 9. Verify login and cookie

```bash
curl -i -X POST http://localhost:8080/auth/login \
  -H 'Content-Type: application/json' \
  -d '{"username":"admin","password":"strongpass123"}'
```

Expected response includes:

```
Set-Cookie: laundry_session=eyJhbGciOiJSUzI1NiIs...; HttpOnly; SameSite=Lax; Path=/
Set-Cookie: csrf_token=...; SameSite=Lax; Path=/
{"ok":true,"expires_in":43200}
```

Save cookies for subsequent requests:

```bash
curl -c cookies.txt -X POST http://localhost:8080/auth/login \
  -H 'Content-Type: application/json' \
  -d '{"username":"admin","password":"strongpass123"}'
```

### Step 10. Populate the machines table

Without records in `machines`, event insertion fails on FK.

```bash
docker compose exec postgres psql -U laundry -d laundry -c "
INSERT INTO machines (id, kind, location) VALUES
  ('washer-01', 'washer', 'point-msk-1'),
  ('dryer-01',  'dryer',  'point-msk-1')
ON CONFLICT (id) DO NOTHING;
"
```

### Step 11. Verify everything works

**Healthcheck:**

```bash
curl http://localhost:8080/health
# {"status":"ok"}

curl http://localhost:8080/readyz
# {"status":"ready","partition_coverage_until":"...","threshold":"..."}
```

**Partitioning:**

```bash
docker compose exec postgres psql -U laundry -d laundry -c "
SELECT parent_table, control, partition_interval, premake
FROM partman.part_config WHERE parent_table = 'public.machine_events';
"
```

**pg_cron:**

```bash
docker compose exec postgres psql -U laundry -d laundry -c "
SELECT jobname, schedule, active FROM cron.job WHERE jobname = 'partman-maintenance';
"
```

**Metrics:**

```bash
curl -s http://localhost:8080/metrics | grep -E 'axum_http_requests_total|mqtt_connected'
```

### Step 12. Send a test MQTT event

```bash
MSYS_NO_PATHCONV=1 docker run --rm \
  -v "$(pwd)/mosquitto/certs:/certs" \
  eclipse-mosquitto:2 \
  mosquitto_pub -d\
    --cafile /certs/ca.crt --insecure \
    -h host.docker.internal -p 8883 \
    -u laundry-client -P "$(grep MQTT_PASSWORD .env | cut -d= -f2)" \
    -t 'laundry/washer-01/events' \
    -m '{
      "type": "cycle_finished",
      "event_id": "550e8400-e29b-41d4-a716-446655440000",
      "machine_id": "washer-1",
      "ts": "2026-10-19T12:00:00Z",
      "duration_sec": 1800
    }'
```

Check that the event is in the DB:

```bash
docker compose exec postgres psql -U laundry -d laundry -c "
SELECT machine_id, event_type, ts, duration_sec FROM machine_events ORDER BY ts DESC LIMIT 5;
"
```

Check statistics over HTTP (using saved cookies):

```bash
CSRF=$(grep csrf_token cookies.txt | awk '{print $7}')
curl -b cookies.txt -H "X-CSRF-Token: $CSRF" \
  "http://localhost:8080/stats/daily?from=2026-10-01T00:00:00Z&to=2026-10-20T00:00:00Z"
```

## Web interface

The Vue 3 SPA is served at `http://localhost:8080/`.

Pages:
- `/login` — login form (sets httpOnly cookie).
- `/` — dashboard with daily cycles chart (Chart.js).
- `/machines` — machine directory (list + add).

### Development mode

```bash
# Terminal 1: backend
cargo run

# Terminal 2: frontend with HMR
cd frontend && npm install && npm run dev
# Open http://localhost:5173 — Vite proxies API to :8080
```

### Production build

```bash
docker compose up -d --build
# Open http://localhost:8080 — axum serves the built dist
```

## Day-to-day operations

### Update the application

```bash
git pull
docker compose up -d --build
```

`migrate` applies new migrations, `app` restarts.

### Logs

```bash
docker compose logs -f app
docker compose logs -f migrate
docker compose logs -f postgres
```

### Stop

```bash
docker compose down          # stop, data preserved
docker compose down -v       # stop and remove data volume
```

### Rotate JWT keys

1. Generate a new pair (Step 4) into a temp folder.
2. Replace `keys/jwt_private.pem` and `keys/jwt_public.pem`.
3. Restart `app`: `docker compose restart app`.

Old tokens become invalid — all users must log in again.

## Monitoring

`/metrics` exposes Prometheus-format metrics:

| Metric | Type | Description |
|---|---|---|
| `axum_http_requests_total` | counter | HTTP requests (endpoint, method, status) |
| `axum_http_requests_duration_seconds` | histogram | HTTP latency |
| `axum_http_requests_pending` | gauge | In-flight requests |
| `mqtt_messages_received_total` | counter | All incoming MQTT messages |
| `mqtt_messages_parsed_total` | counter | Successfully parsed JSON |
| `mqtt_parse_errors_total` | counter | JSON parse errors |
| `mqtt_events_rejected_total` | counter | Rejected by `validate()` (ts) |
| `mqtt_events_valid_total` | counter | Passed validation |
| `mqtt_connected` | gauge | 1 = connected, 0 = not |
| `mqtt_connection_errors_total` | counter | Connection errors |
| `db_insert_total` | counter | Successful event inserts |
| `db_insert_errors_total` | counter | Insert errors |
| `db_insert_duration_seconds` | histogram | Insert latency |
| `db_upsert_last_seen_errors_total` | counter | `machine_last_seen` upsert errors |

Example `prometheus.yml` scrape config:

```yaml
scrape_configs:
  - job_name: laundry-stats
    static_configs:
      - targets: ['app:8080']
    metrics_path: /metrics
```

## Troubleshooting

| Symptom | Cause | Fix |
|---|---|---|
| `app` fails to start, logs say `JWT_PRIVATE_KEY_PATH must be set` | Missing env vars | Check `.env` and `docker-compose.yml` |
| `app` fails to start, `invalid RSA private key` | Key is not PEM/PKCS#8 | Regenerate: `openssl genpkey -algorithm RSA ...` |
| MQTT: `tls error` | SAN in certificate does not match `MQTT_HOST` | Regenerate cert with `subjectAltName=DNS:mosquitto` |
| MQTT: `not authorized` | Wrong password or `allow_anonymous false` without `passwd` | Recreate `passwd` (Step 5) |
| `/readyz` → 503 `partition coverage too short` | `pg_cron` did not run `run_maintenance_proc()` | Check `cron.job`, Postgres logs, permissions |
| `insert_event` → FK violation | Machine is not in `machines` | Add it (Step 10) |
| `migrate` → `permission denied to create extension` | DB user is not superuser | Use `POSTGRES_USER=laundry` as superuser (default in the image) |
| Login returns 403 on POST requests | Missing/invalid `X-CSRF-Token` | Read `csrf_token` cookie and send it in the header |

## Project structure

```
.
├── Cargo.toml
├── Dockerfile                 # Rust app build
├── Dockerfile.postgres        # PostgreSQL + pg_cron + pg_partman
├── docker-compose.yml
├── .env.example
├── README.md
├── keys/                      # RSA keys (do not commit)
│   ├── jwt_private.pem
│   └── jwt_public.pem
├── mosquitto/
│   ├── config/
│   │   ├── mosquitto.conf
│   │   └── passwd             # do not commit
│   └── certs/                 # do not commit *.key
│       ├── ca.crt
│       ├── ca.key
│       ├── server.crt
│       ├── server.csr
│       └── server.key
├── migrations/
│   ├── 20261019_init_machines.sql
│   ├── 20261019_init_users.sql
│   ├── 20261019_init_partitioned_events.sql
│   ├── 20261019_register_partman.sql
│   ├── 20261019_schedule_maintenance.sql
│   └── 20261020_init_machine_last_seen.sql
├── frontend/                  # Vue 3 SPA
│   ├── index.html
│   ├── package.json
│   ├── vite.config.js
│   └── src/
│       ├── main.js
│       ├── App.vue
│       ├── router.js
│       ├── api.js
│       └── views/
│           ├── LoginView.vue
│           ├── DashboardView.vue
│           └── MachinesView.vue
└── src/
    ├── main.rs
    ├── config.rs
    ├── models.rs
    ├── db.rs
    ├── auth.rs
    ├── mqtt.rs
    ├── stats.rs
    └── http.rs
```