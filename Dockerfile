# ═════════════════════════════════════════════
# Stage 1: frontend (Vue 3 + Vite)
# ═════════════════════════════════════════════
FROM node:22-alpine AS frontend-builder

WORKDIR /web

# Сначала только манифесты — для кэширования npm install
COPY frontend/package.json frontend/package-lock.json* ./
RUN npm install

# Затем исходники и сборка
COPY frontend/ ./
RUN npm run build


# ═════════════════════════════════════════════
# Stage 2: backend (Rust)
# ═════════════════════════════════════════════
FROM rust:1.90-bookworm AS builder

WORKDIR /app

# libudev-dev нужен для сборки serialport (зависимость cashcode).
# pkg-config — чтобы serialport нашёл libudev через pkg-config.
RUN apt-get update && apt-get install -y --no-install-recommends \
    libudev-dev \
    pkg-config \
    && rm -rf /var/lib/apt/lists/*

# Кэшируем зависимости: копируем манифесты и «пустой» main.rs
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo 'fn main() {}' > src/main.rs && cargo build --release

# Копируем реальный код и собранный frontend
COPY . .
COPY --from=frontend-builder /web/dist ./frontend/dist

# Пересобираем с реальным кодом
RUN touch src/main.rs && cargo build --release


# ═════════════════════════════════════════════
# Stage 3: runtime (минимальный образ)
# ═════════════════════════════════════════════
FROM debian:bookworm-slim

# curl нужен для healthcheck в docker-compose.yml
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    libudev1 \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app

# Бинарник приложения
COPY --from=builder /app/target/release/laundry-stats .

# Миграции SQLx (migrate ищет ./migrations относительно WORKDIR /app)
COPY migrations/ ./migrations/

# Собранный Vue SPA (axum раздаёт его через ServeDir)
COPY --from=frontend-builder /web/dist ./frontend/dist

# Порт HTTP-сервера (информативно, не влияет на работу)
EXPOSE 8080

# Подкоманда по умолчанию: обычный запуск (не migrate)
CMD ["./laundry-stats"]
