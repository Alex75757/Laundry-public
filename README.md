# laundry-stats

Self-service laundry statistics and control service. Accepts events from controllers over MQTT (TLS + password), stores them in a partitioned PostgreSQL table, exposes aggregates over HTTP with JWT authentication (RS256, httpOnly cookie), and sends commands back to machines. The Mosquitto Dynamic Security Plugin provisions MQTT users, roles and ACLs automatically when machines are created via the web UI. MQTT passwords for machines are stored encrypted (AES-256-GCM) and shown in the web UI on demand.

## Requirements

- Docker Engine 20.10+
- Docker Compose v2
- OpenSSL (for keys and certificates)
- Free ports: `5432` (PostgreSQL), `8883` (MQTT), `8080` (HTTP)

## Platform notes

Commands are written for **bash** (Linux, macOS, WSL, or Git Bash on Windows) and **PowerShell** where noted. On Windows:

- **Git Bash** — for `openssl` and `mosquitto_ctrl` with `$CONTROL` escaping.
- **PowerShell** — for `docker compose exec`, because Git Bash (MinTTY) hangs on TTY.

## Architecture

```
┌─────────────┐   MQTT/TLS    ┌──────────────┐    SQL     ┌──────────────────┐
│ Controllers │ ────────────► │ Mosquitto    │ ─────────► │  laundry-stats   │
│ (washers)   │   :8883       │ (broker)     │            │  (Rust/axum)     │
└─────────────┘               └──────────────┘            └────────┬─────────┘
       ▲                              ▲                            │
       │  commands                    │  ACL (dynamic)             │
       └──────────────────────────────┴────────────────────────────┘
                                                                   │
                                          ┌────────────────────────┼────────────────────────┐
                                          ▼                        ▼                        ▼
                                   ┌─────────────┐        ┌─────────────────┐      ┌──────────────┐
                                   │ PostgreSQL  │        │  HTTP :8080     │      │  /metrics    │
                                   │ + pg_partman│        │  (JWT RS256)    │      │  Prometheus  │
                                   │ + pg_cron   │        │  Vue 3 SPA      │      │  scrape      │
                                   └─────────────┘        └─────────────────┘      └──────────────┘
                                                                                          ▲
                                                                                          │
                                                                                  ┌───────┴────────┐
                                                                                  │  Prometheus    │
                                                                                  │  server        │
                                                                                  └────────────────┘
```

Two MQTT clients are used by `laundry-stats`:

- **`laundry-stats`** — main client. Subscribes to `laundry/+/events`, publishes to `laundry/{machine_id}/commands`. It **never** touches `$CONTROL`, so the Dynamic Security Plugin never disconnects it when policies change.
- **`provisioner`** — dedicated client that only talks to `$CONTROL/dynamic-security/v1` (createClient, createRole, addRoleACL, addClientRole, deleteClient, deleteRole). Used **only** during machine provisioning. If the plugin disconnects it, the main client is unaffected.

- **MQTT listener**: validates `ts` (max +1h future, max 30d past), writes idempotently (`ON CONFLICT (event_id, ts) DO NOTHING`), updates `machine_last_seen`.
- **PostgreSQL**: `machine_events` partitioned monthly via `pg_partman`; `pg_cron` calls `run_maintenance_proc()` daily.
- **Machine passwords**: generated (12–15 chars) on creation, encrypted with AES-256-GCM using `SECRET_KEY` from `.env`, stored in `machines.mqtt_password_encrypted`. Decrypted on `GET /api/machines` and shown in the UI.
- **HTTP (axum)**: `/health`, `/readyz`, `/auth/*`, `/api/machines`, `/stats/*`, `/metrics`.
- **JWT**: RS256, httpOnly cookie. **CSRF**: double-submit cookie.
- **Rate limiting**: `tower-governor` on `/auth/*`.
- **Metrics**: `axum-prometheus` + `metrics`. Prometheus scrapes `/metrics`.
- **Frontend**: Vue 3 SPA (Composition API) built with Vite, served by axum from `frontend/dist`.

## End-to-end architecture

The full chain from a customer at the kiosk to the physical machine:

```
┌─────────────────┐   HTTPS    ┌──────────────────┐   MQTT/TLS   ┌──────────────┐   MQTT/TLS   ┌──────────────┐
│ Kiosk (Vue)     │ ─────────► │  laundry-stats   │ ───────────► │  Mosquitto   │ ───────────► │  ESP32       │
│ /kiosk          │ ◄───────── │  (Rust/axum)     │ ◄─────────── │  (broker)    │ ◄─────────── │  (machine)   │
└─────────────────┘  status    └────────┬─────────┘   commands   └──────────────┘   events     └──────┬───────┘
                                         │                                                             │
                                         │ SQL                                                         │ GPIO
                                         ▼                                                             ▼
                                  ┌─────────────┐                                              ┌──────────────┐
                                  │ PostgreSQL  │                                              │ Machine PCB  │
                                  │ + pg_partman│                                              │ (pulse/start)│
                                  │ + pg_cron   │                                              └──────────────┘
                                  └─────────────┘
```

**Roles:**

- **Kiosk (Vue, `/kiosk`)** — customer-facing UI in the laundry. Shows free machines, initiates payment, displays status. Talks only to `laundry-stats` over HTTPS with a `X-Kiosk-Token`. No direct MQTT or DB access.
- **`laundry-stats`** — orchestrator. Validates kiosk token, creates orders, calls the payment provider, publishes `start` commands to `laundry/{machine_id}/commands`, stores order status.
- **Mosquitto** — MQTT broker with TLS and Dynamic Security Plugin. Each machine (ESP32) has its own MQTT user and ACL: publish only to its `laundry/{id}/events`, subscribe only to its `laundry/{id}/commands`.
- **ESP32** — on-machine controller. Subscribes to commands, drives a relay to emulate the machine's «start» / coin pulse, reads a current sensor (ACS712/SCT-013), publishes `cycle_started` / `cycle_finished` / `heartbeat` back to MQTT.
- **Machine PCB** — the physical control board. ESP32 does **not** drive the motor directly; it only closes the pulse/start input via an opto-isolated relay.
- **PostgreSQL** — stores `machines`, `users`, `machine_events` (partitioned), `machine_last_seen`, and (optionally) `orders`.

**Data flow (one wash):**

1. Customer taps a free machine on the kiosk.
2. Kiosk calls `POST /api/kiosk/order` (with `X-Kiosk-Token`). `laundry-stats` creates an order and returns a QR code / payment link.
3. Customer pays. The payment provider calls a webhook on `laundry-stats` (or the kiosk polls `GET /api/kiosk/order/{id}` until `paid`).
4. On `paid`, `laundry-stats` publishes `{"action":"start","order_id":"..."}` to `laundry/{machine_id}/commands`.
5. ESP32 receives the command, closes the relay for ~500 ms, then reads the current sensor.
6. If current is detected, ESP32 publishes `cycle_started`; while current flows, it publishes `heartbeat` every 30 s; when current drops, it publishes `cycle_finished` with `duration_sec`.
7. `laundry-stats` stores the event in `machine_events` and updates `machine_last_seen`. The kiosk sees the new status on the next poll.

**What lives on the machine (ESP32):**

- ESP32 (Wi-Fi, MQTT/TLS client).
- Opto-isolated relay module (start/pulse input).
- Current sensor (ACS712 or SCT-013) for real cycle detection.
- 220V → 5V power supply (e.g. Hi-Link HLK-PM01).
- Harness to the machine's pulse/coin connector (model-specific).

> ESP32 never connects to 220V or motor circuits directly. Only the relay contacts touch the machine's low-voltage control input, and only through an opto-isolator.

**Kiosk endpoints (planned):**

- `GET /api/kiosk/machines` — list of machines with `id`, `kind`, `status` (`free` / `busy`), no admin fields.
- `POST /api/kiosk/order` — create an order, return `order_id` and `qr_url`.
- `GET /api/kiosk/order/{id}` — order status (`pending` / `paid` / `failed`).

All kiosk endpoints require `X-Kiosk-Token` (value from `KIOSK_TOKEN` in `.env`). They are **not** protected by JWT — the kiosk is a separate trust boundary.

## Installation

### Step 0. Prepare the shell

Open **Git Bash** in the project directory:

```bash
cd /c/Users/Alexei/Job/Laundry-DeepSeek
```

Define a shortcut for OpenSSL:

```bash
OPENSSL="/c/Program Files/Git/usr/bin/openssl.exe"
[ -x "$OPENSSL" ] || { echo "openssl not found. Install Git for Windows."; exit 1; }
```

### Step 1. Clone the repository

```bash
git clone <repo-url> laundry-stats
cd laundry-stats
```

### Step 2. Create `.env`

```bash
cp .env.example .env
```

Set at least:

```env
POSTGRES_PASSWORD=<strong-password>
MQTT_USERNAME=laundry-stats
MQTT_PASSWORD=<strong-password-for-laundry-stats>
MQTT_PROVISIONER_USERNAME=provisioner
MQTT_PROVISIONER_PASSWORD=<strong-password-for-provisioner>
MQTT_ADMIN_PASSWORD=strongPass123
ADMIN_REGISTRATION_KEY=<long-random-string>
SECRET_KEY=<base64-encoded-32-bytes>
```

Generate random strings:

```bash
"$OPENSSL" rand -base64 48   # for passwords and ADMIN_REGISTRATION_KEY
"$OPENSSL" rand -base64 32   # for SECRET_KEY only (must decode to 32 bytes)
```

> **Important:** `MQTT_USERNAME` must be `laundry-stats`, `MQTT_PROVISIONER_USERNAME` must be `provisioner`. MQTT passwords and `ADMIN_REGISTRATION_KEY` must be at least **12 characters**. `SECRET_KEY` must be **exactly 32 bytes after base64 decoding** (44 chars ending with `=`). If it decodes to 48 bytes, the app panics with `SECRET_KEY must be 32 bytes`.

### Step 3. Generate Mosquitto certificates (TLS)

> Git Bash converts `/CN=...` into a Windows path. Use `MSYS_NO_PATHCONV=1` for every `openssl` call with `/...`.

```bash
mkdir -p mosquitto/certs && cd mosquitto/certs

MSYS_NO_PATHCONV=1 "$OPENSSL" req -new -x509 -days 3650 -extensions v3_ca \
  -keyout ca.key -out ca.crt -subj "/CN=Laundry-CA"

"$OPENSSL" genrsa -out server.key 2048

MSYS_NO_PATHCONV=1 "$OPENSSL" req -new -out server.csr -key server.key \
  -subj "/CN=mosquitto" \
  -addext "subjectAltName=DNS:mosquitto,DNS:localhost"

cat > san.cnf <<'EOF'
subjectAltName=DNS:mosquitto,DNS:localhost
EOF

"$OPENSSL" x509 -req -in server.csr -CA ca.crt -CAkey ca.key \
  -CAcreateserial -out server.crt -days 3650 \
  -extfile san.cnf

cd ../..
```

Verify SAN (from the project root):

```bash
"$OPENSSL" x509 -in mosquitto/certs/server.crt -text -noout | grep -A1 "Subject Alternative Name"
# Expected: DNS:mosquitto, DNS:localhost
```

### Step 4. Generate RSA keys for JWT (RS256)

```bash
mkdir -p keys

"$OPENSSL" genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 \
  -out keys/jwt_private.pem

"$OPENSSL" rsa -in keys/jwt_private.pem -pubout -out keys/jwt_public.pem

"$OPENSSL" rsa -in keys/jwt_private.pem -check
# Expected: RSA key ok
```

> `keys/jwt_private.pem` is a secret. Do not commit `keys/`.

### Step 5. Configure Mosquitto with Dynamic Security Plugin

**5.1. Initialise the plugin (one time)**

The plugin must write to `dynamic-security.json` at runtime. Create the file from a container running as `mosquitto`:

```bash
MSYS_NO_PATHCONV=1 docker run --rm --user mosquitto \
  -v "$(pwd)/mosquitto/config:/mosquitto/config" \
  eclipse-mosquitto:2 \
  mosquitto_ctrl dynsec init /mosquitto/config/dynamic-security.json admin "пароль-из-env"
```

Replace `"пароль-из-env"` with `MQTT_ADMIN_PASSWORD` (≥12 chars).

**5.2. `mosquitto/config/mosquitto.conf`**

```conf
plugin /usr/lib/mosquitto_dynamic_security.so
plugin_opt_config_file /mosquitto/config/dynamic-security.json
enable_control_api true

listener 8883
cafile /mosquitto/certs/ca.crt
certfile /mosquitto/certs/server.crt
keyfile /mosquitto/certs/server.key
tls_version tlsv1.2
```

> Do **not** add `password_file`, `acl_file`, or `per_listener_settings true` — they conflict with the plugin.

**5.3. Writable JSON**

Mount `mosquitto/config` read-write (not `:ro`), otherwise the plugin cannot persist changes:

```yaml
volumes:
  - ./mosquitto/config:/mosquitto/config
```

### Step 6. Start the stack

```bash
docker compose up -d --build
docker compose ps
```

Expected: `postgres` — `healthy`, `mosquitto` — `running`, `migrate` — `exited (0)`, `app` — `running`, `healthy`.

### Step 7. Provision `laundry-stats` and `provisioner`

Execute in **PowerShell**:

```powershell
function MOSQ_CTRL {
    docker compose exec mosquitto mosquitto_ctrl -h localhost -p 8883 `
        --cafile /mosquitto/certs/ca.crt --insecure `
        -u admin -P "strongPass123" @args
}

# Main client (events + commands, no $CONTROL)
MOSQ_CTRL dynsec createClient laundry-stats "ВАШ_MQTT_PASSWORD"
MOSQ_CTRL dynsec createRole stats-role
MOSQ_CTRL dynsec addRoleACL stats-role subscribePattern 'laundry/+/events' allow
MOSQ_CTRL dynsec addRoleACL stats-role publishClientSend 'laundry/+/commands' allow
MOSQ_CTRL dynsec addClientRole laundry-stats stats-role

# Provisioner (only $CONTROL)
MOSQ_CTRL dynsec createClient provisioner "ВАШ_MQTT_PROVISIONER_PASSWORD"
MOSQ_CTRL dynsec createRole provisioner-role
MOSQ_CTRL dynsec addRoleACL provisioner-role publishClientSend '$CONTROL/dynamic-security/v1' allow
MOSQ_CTRL dynsec addRoleACL provisioner-role subscribeLiteral '$CONTROL/dynamic-security/v1/response' allow
MOSQ_CTRL dynsec addRoleACL provisioner-role publishClientReceive '$CONTROL/dynamic-security/v1/response' allow
MOSQ_CTRL dynsec addClientRole provisioner provisioner-role
```

> Use **single quotes** in PowerShell for `$CONTROL/...`. In bash, escape as `\$CONTROL/...`.

> `subscribeLiteral` — for exact topics (no `+`/`#`); `subscribePattern` — for wildcards.

> `laundry-stats` must **not** have `$CONTROL` rights. Otherwise the plugin disconnects it when policies change, and events/commands stop.

### Step 8. Create the first administrator

```bash
ADMIN_KEY=$(grep '^ADMIN_REGISTRATION_KEY=' .env | cut -d= -f2-)

curl -X POST http://localhost:8080/auth/register \
  -H 'Content-Type: application/json' \
  -H "X-Admin-Key: $ADMIN_KEY" \
  -d '{"username":"admin","password":"strongPass123","role":"admin"}'
```

### Step 9. Verify login and cookie

```bash
curl -i -c cookies.txt -X POST http://localhost:8080/auth/login \
  -H 'Content-Type: application/json' \
  -d '{"username":"admin","password":"strongPass123"}'
```

Expected headers:

```
Set-Cookie: laundry_session=...; HttpOnly; SameSite=Lax; Path=/
Set-Cookie: csrf_token=...; SameSite=Lax; Path=/
```

Body: `{"ok":true,"expires_in":43200}`.

### Step 10. Create a machine via web UI

Open `http://localhost:8080/machines` and add a machine (e.g. `washer-01`). On `POST /api/machines`:

1. Password (12–15 chars) is generated and encrypted with `SECRET_KEY` (AES-256-GCM).
2. Machine is inserted into `machines` with `mqtt_password_encrypted`.
3. **`provisioner`** publishes `createClient`, `createRole`, two `addRoleACL`, `addClientRole` to `$CONTROL/dynamic-security/v1`, each with `correlationData`, waiting for the reply on `$CONTROL/dynamic-security/v1/response`.
4. Returns the generated MQTT password (shown in the UI and stored encrypted).

If any provisioning step fails, the machine is removed from the DB and the API returns `500`.

> Password is visible in the «Пароль» column of the machines table (decrypted on `GET /api/machines`). It can be copied via the 📋 button. If `SECRET_KEY` is lost, stored passwords cannot be decrypted.

### Step 11. Verify

```bash
curl -s http://localhost:8080/health
curl -s http://localhost:8080/readyz

docker compose exec postgres psql -U laundry -d laundry -c "
SELECT parent_table, control, partition_interval, premake
FROM partman.part_config WHERE parent_table = 'public.machine_events';"

docker compose exec postgres psql -U laundry -d laundry -c "
SELECT jobname, schedule, active FROM cron.job WHERE jobname = 'partman-maintenance';"

curl -s http://localhost:8080/metrics | grep -E 'axum_http_requests_total|mqtt_connected'
```

### Step 12. Send a test MQTT event

**Option A: machine credentials** (visible in the UI)

```bash
MQTT_PASS="<password from the «Пароль» column>"

MSYS_NO_PATHCONV=1 docker run --rm \
  -v "$(pwd)/mosquitto/certs:/certs" \
  eclipse-mosquitto:2 \
  mosquitto_pub \
    --cafile /certs/ca.crt --insecure \
    -h host.docker.internal -p 8883 \
    -u washer-01 -P "$MQTT_PASS" \
    -t "laundry/washer-01/events" \
    -m '{"type":"cycle_finished","event_id":"550e8400-e29b-41d4-a716-446655440000","machine_id":"washer-01","ts":"2026-10-27T12:00:00Z","duration_sec":1800}'
```

**Option B: dedicated test client** (no machine password needed)

```powershell
MOSQ_CTRL dynsec createClient test-publisher "test-password-123"
MOSQ_CTRL dynsec createRole test-publisher-role
MOSQ_CTRL dynsec addRoleACL test-publisher-role publishClientSend 'laundry/+/events' allow
MOSQ_CTRL dynsec addClientRole test-publisher test-publisher-role
```

Send the event:

```bash
MSYS_NO_PATHCONV=1 docker run --rm \
  -v "$(pwd)/mosquitto/certs:/certs" \
  eclipse-mosquitto:2 \
  mosquitto_pub \
    --cafile /certs/ca.crt --insecure \
    -h host.docker.internal -p 8883 \
    -u test-publisher -P "test-password-123" \
    -t "laundry/washer-01/events" \
    -m '{"type":"cycle_finished","event_id":"550e8400-e29b-41d4-a716-446655440000","machine_id":"washer-01","ts":"2026-10-27T12:00:00Z","duration_sec":1800}'
```

`machine_id` must exist in `machines`. If missing:

```bash
docker compose exec postgres psql -U laundry -d laundry -c "INSERT INTO machines (id, kind, location) VALUES ('washer-01', 'washer', 'test') ON CONFLICT (id) DO NOTHING;"
```

Check the DB:

```bash
docker compose exec postgres psql -U laundry -d laundry -c "
SELECT machine_id, event_type, ts, duration_sec
FROM machine_events ORDER BY ts DESC LIMIT 5;"
```

Remove the test client:

```powershell
MOSQ_CTRL dynsec deleteClient test-publisher
MOSQ_CTRL dynsec deleteRole test-publisher-role
```

### Step 13. Verify ACL isolation

```bash
MSYS_NO_PATHCONV=1 docker run --rm \
  -v "$(pwd)/mosquitto/certs:/certs" \
  eclipse-mosquitto:2 \
  mosquitto_pub \
    --cafile /certs/ca.crt --insecure \
    -h host.docker.internal -p 8883 \
    -u washer-01 -P "$MQTT_PASS" \
    -t "laundry/dryer-01/events" \
    -m '{"type":"heartbeat","machine_id":"dryer-01","ts":"2026-10-27T12:00:00Z"}'
```

The broker rejects the publish. The event does **not** appear in the DB.

## Web interface

`http://localhost:8080/` — Vue 3 SPA.

- `/login` — login form (sets httpOnly cookie).
- `/` — dashboard with daily cycles chart.
- `/machines` — machine directory:
  - **Add** a machine: generates MQTT password (12–15 chars), encrypts it, provisions MQTT user/role/ACL, returns the password.
  - **Password column**: shows the decrypted password for each machine, with a 📋 copy button.
  - **Edit** kind and location (only for active machines).
  - **Archive** / **Restore** — hides a machine without deleting history.
  - **Delete** — only if the machine has no history.
  - Toggle «Show archived».

### Development mode

```bash
# Terminal 1: backend
cargo run

# Terminal 2: frontend
cd frontend
npm install
npm run dev
# http://localhost:5173 — Vite proxies API to :8080
```

### Production build

```bash
docker compose up -d --build
# http://localhost:8080
```

## Day-to-day operations

```bash
# Update
git pull
docker compose up -d --build

# Logs
docker compose logs -f app
docker compose logs -f mosquitto
docker compose logs -f postgres

# Stop (data preserved)
docker compose down

# Stop and remove volume
docker compose down -v
```

### Rotate JWT keys

```bash
"$OPENSSL" genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 -out keys/jwt_private.pem
"$OPENSSL" rsa -in keys/jwt_private.pem -pubout -out keys/jwt_public.pem
docker compose restart app
```

Old tokens become invalid — all users must log in again.

### Rotate a machine's MQTT password

```powershell
MOSQ_CTRL dynsec setClientPassword washer-01 "new-password"
```

Then update `machines.mqtt_password_encrypted` in the DB manually (or add a dedicated endpoint), because the stored ciphertext is now out of sync with Mosquitto.

### Rotate the `provisioner` password

```powershell
MOSQ_CTRL dynsec setClientPassword provisioner "new-provisioner-password"
```

Then update `MQTT_PROVISIONER_PASSWORD` in `.env` and restart `app`.

### Rotate `SECRET_KEY`

`SECRET_KEY` encrypts machine passwords in the DB. Rotating it **invalidates all stored passwords** — they cannot be decrypted with the new key. To rotate without data loss, you would need to decrypt with the old key and re-encrypt with the new one (not implemented). For local development, it's safe to rotate and re-create machines.

## Events

`machine_events` stores five event types. The `type` field in the JSON payload must exactly match one of these values (typos like `payment_recieved` are rejected with `unknown variant`).

| Type | Required fields | Affects `cycles` | Affects `revenue_rub` | Updates `machine_last_seen` |
|---|---|---|---|---|
| `cycle_started` | `machine_id`, `ts`, optional `program_code` | no | no | yes |
| `cycle_finished` | `machine_id`, `ts`, `duration_sec` | **yes** | no | yes |
| `cycle_failed` | `machine_id`, `ts`, `reason` | no | no | yes |
| `payment_received` | `machine_id`, `ts`, `amount_rub` | no | **yes** | yes |
| `heartbeat` | `machine_id`, `ts` | no | no | yes |

`event_id` is optional; if omitted, the server generates a UUID v4. If provided, `(event_id, ts)` is used for idempotency (`ON CONFLICT DO NOTHING`).

`ts` is validated: not more than **1 hour in the future**, not older than **30 days**.

Examples:

```json
{"type":"cycle_started","event_id":"550e8400-e29b-41d4-a716-446655440000","machine_id":"washer-01","ts":"2026-10-28T12:00:00Z","program_code":"cotton-40"}
{"type":"cycle_finished","event_id":"550e8400-e29b-41d4-a716-446655440001","machine_id":"washer-01","ts":"2026-10-28T12:30:00Z","duration_sec":1800}
{"type":"cycle_failed","event_id":"550e8400-e29b-41d4-a716-446655440002","machine_id":"washer-01","ts":"2026-10-28T12:30:00Z","reason":"drain error"}
{"type":"payment_received","event_id":"550e8400-e29b-41d4-a716-446655440003","machine_id":"washer-01","ts":"2026-10-28T12:00:00Z","amount_rub":300.0}
{"type":"heartbeat","event_id":"550e8400-e29b-41d4-a716-446655440004","machine_id":"washer-01","ts":"2026-10-28T12:00:00Z"}
```

## Monitoring

| Metric | Type | Description |
|---|---|---|
| `axum_http_requests_total` | counter | HTTP requests |
| `axum_http_requests_duration_seconds` | histogram | HTTP latency |
| `axum_http_requests_pending` | gauge | In-flight requests |
| `mqtt_messages_received_total` | counter | Incoming MQTT messages |
| `mqtt_messages_parsed_total` | counter | Parsed JSON |
| `mqtt_parse_errors_total` | counter | JSON parse errors |
| `mqtt_events_rejected_total` | counter | Rejected by `validate()` |
| `mqtt_events_valid_total` | counter | Passed validation |
| `mqtt_connected` | gauge | 1 = connected |
| `mqtt_connection_errors_total` | counter | Connection errors |
| `db_insert_total` | counter | Successful inserts |
| `db_insert_errors_total` | counter | Insert errors |
| `db_insert_duration_seconds` | histogram | Insert latency |
| `db_upsert_last_seen_errors_total` | counter | `machine_last_seen` errors |

Example `prometheus.yml`:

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
| `app` panics: `SECRET_KEY must be 32 bytes: [...]` | `SECRET_KEY` decodes to ≠32 bytes (e.g. generated with `-base64 48`) | Generate with `openssl rand -base64 32` (44 chars, ends with `=`) |
| `invalid RSA private key` | Key is not PEM/PKCS#8 | Regenerate (Step 4) |
| `migrate` → `schema "partman" does not exist` | Migration order broken | `20261018_*` must run first; reset with `docker compose down -v` |
| `migrate` → `Unable to find given parent table` | `machine_events` not created before `create_parent()` | `init_partitioned_events` must have a **lower version** than `register_partman` |
| `migrate` → `migration 20261025 was previously applied but has been modified` | An already-applied migration file was edited | Do not edit applied migrations; create a new one with a higher version. For local dev: `docker compose down -v` |
| `migrate` → `MQTT_USERNAME must be set` | `Config::from_env()` called before `migrate` check | Move the `if args[1] == "migrate"` block before `Config::from_env()` |
| `mosquitto_ctrl dynsec init` → `Empty password` | Interactive prompt lost input | Pass password as an argument (Step 5.1) |
| `mosquitto_ctrl dynsec init` → `File exists` | File already present | Remove `dynamic-security.json` or skip `init` |
| `mosquitto_ctrl` → `Not authorized` | `dynamic-security.json` not writable, or conflicting directives | Recreate via `docker run --user mosquitto` (Step 5.1); remove `password_file`/`acl_file`/`per_listener_settings` |
| ACL shows `\/dynamic-security/...` | Shell expanded `$CONTROL` | Use **single quotes** in PowerShell, `\$CONTROL` in bash (Step 7) |
| `app` → `NotAuthorized` on connect | Wrong `MQTT_USERNAME` or missing ACL | Set `MQTT_USERNAME=laundry-stats`; check `stats-role` |
| `app` → `ConnectionAborted` during machine creation | `laundry-stats` had `$CONTROL` rights, plugin disconnected it | Remove `$CONTROL` from `stats-role`; use `provisioner` (Step 7) |
| `POST /api/machines` → `timeout` | `provisioner` not receiving reply | Ensure `provisioner-role` has `subscribeLiteral` + `publishClientReceive` on `$CONTROL/.../response`; ensure `prov_tx` in `AppState` is the same channel as in `provisioner_loop` |
| `POST /api/machines` → `net::ERR_EMPTY_RESPONSE` | Panic in handler (often `SECRET_KEY` or missing column) | Check `docker compose logs app` for `panicked at`; fix the cause |
| Password column shows `—` for new machines | `mqtt_password` not returned by `GET /api/machines`, or template missing `<td>` | Check DevTools → Network → Response for `mqtt_password`; check `MachinesView.vue` has `<td>` for password |
| `mosquitto_pub` → `Bad file descriptor` | Git Bash + Docker stdio | Use PowerShell for `docker run` |
| `docker compose exec` hangs | Git Bash MinTTY TTY | Use PowerShell |
| `/readyz` → 503 | `pg_cron` did not run maintenance | Check `cron.job`, Postgres logs |
| `insert_event` → FK violation | Machine not in `machines` | Add via web UI or SQL |
| `revenue_rub` = 0 | No `payment_received` events | Send `{"type":"payment_received",...,"amount_rub":300.0}` |
| `unknown variant` in `type` | Typo (e.g. `payment_recieved`) | Use `cycle_started`, `cycle_finished`, `cycle_failed`, `payment_received`, `heartbeat` |

## Project structure

```
.
├── Cargo.toml
├── Dockerfile                 # Rust app + Vue frontend
├── Dockerfile.postgres        # PostgreSQL + pg_cron + pg_partman
├── Dockerfile.mosquitto       # Mosquitto + config (Dynamic Security)
├── docker-compose.yml
├── .env.example
├── README.md
├── keys/                      # RSA keys (do not commit)
├── mosquitto/
│   ├── config/
│   │   ├── mosquitto.conf
│   │   └── dynamic-security.json  # Managed by the plugin
│   └── certs/                 # do not commit *.key
├── migrations/
│   ├── 20261018_init_partman_extension.sql
│   ├── 20261019_init_machines.sql
│   ├── 20261020_init_users.sql
│   ├── 20261021_init_partitioned_events.sql
│   ├── 20261022_register_partman.sql
│   ├── 20261023_schedule_maintenance.sql
│   ├── 20261024_init_machine_last_seen.sql
│   ├── 20261025_add_machine_archived_at.sql
│   └── 20261026_add_machine_password.sql
├── frontend/                  # Vue 3 SPA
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