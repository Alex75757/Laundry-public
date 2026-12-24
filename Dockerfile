# ═════════════════════════════════════════════
# Stage 1: backend (Rust)
# ═════════════════════════════════════════════
FROM rust:1.90-bookworm AS builder

WORKDIR /app

RUN apt-get update && apt-get install -y --no-install-recommends \
    libudev-dev \
    pkg-config \
    && rm -rf /var/lib/apt/lists/*


COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo 'fn main() {}' > src/main.rs && cargo build --release

# 2. Явно копируем всё, что нужно макросам на этапе компиляции
COPY migrations ./migrations
COPY emulator ./emulator
COPY src ./src
# если есть другие папки/файлы, нужные при компиляции (например, frontend/dist для include_dir), добавьте их

RUN touch src/main.rs && cargo build --release


# ═════════════════════════════════════════════
# Stage 2: runtime (минимальный образ)
# ═════════════════════════════════════════════
FROM debian:bookworm-slim

# curl нужен для healthcheck в docker-compose.yml
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    libudev1 \
    && rm -rf /var/lib/apt/lists/*

    # ── Сертификат Минцифры для MAX API ──
COPY russian_trusted_root_ca.cer /usr/local/share/ca-certificates/russian_trusted_root_ca.crt
RUN update-ca-certificates

WORKDIR /app

# Бинарник приложения
COPY --from=builder /app/target/release/laundry-stats .

# Миграции SQLx (migrate ищет ./migrations относительно WORKDIR /app)
COPY migrations/ ./migrations/

# # Собранный Vue SPA (axum раздаёт его через ServeDir)
# COPY --from=frontend-builder /web/dist ./frontend/dist

# Порт HTTP-сервера (информативно, не влияет на работу)
EXPOSE 8080

# Подкоманда по умолчанию: обычный запуск (не migrate)
CMD ["./laundry-stats"]
