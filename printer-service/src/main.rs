mod escpos;
mod printer;
mod qr;

use axum::{
    extract::State,
    http::StatusCode,
    routing::{get, post},
    Json, Router,
};
use escpos::{render_receipt, ReceiptRequest};
use printer::{Printer, SharedPrinter};
use std::sync::Arc;
use tokio::sync::Mutex;

#[derive(Clone)]
struct AppState {
    printer: SharedPrinter,
}

async fn print(
    State(state): State<AppState>,
    Json(req): Json<ReceiptRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let bytes = render_receipt(&req);

    let mut p = state.printer.lock().await;
    p.print(&bytes).map_err(|e| {
        tracing::error!(error = %e, order_id = %req.order_id, "print failed");
        (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
    })?;

    tracing::info!(order_id = %req.order_id, "printed");
    Ok(Json(serde_json::json!({
        "ok": true,
        "order_id": req.order_id,
    })))
}

async fn health(State(state): State<AppState>) -> Json<serde_json::Value> {
    let mut p = state.printer.lock().await;
    let (ready, error) = match p.probe() {
        Ok(()) => (true, None),
        Err(e) => (false, Some(e)),
    };
    Json(serde_json::json!({
        "status": if ready { "ok" } else { "degraded" },
        "service": "laundry-printer",
        "ready": ready,
        "error": error,
    }))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Инициализация логов (RUST_LOG=info по умолчанию)
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    // ── Порт принтера из env (Linux: /dev/ttyUSB0, Windows: COM3) ──
    let port_name = match std::env::var("PRINTER_PORT") {
    Ok(v) if !v.is_empty() => {
        tracing::info!("Printer: используем порт из PRINTER_PORT={:?}", v);
        v
    }
    Ok(_) => {
        let def = if cfg!(windows) { "COM3".to_string() } else { "/dev/ttyUSB0".to_string() };
        tracing::warn!("Printer: PRINTER_PORT задан пустым, используем дефолт {:?}", def);
        def
    }
    Err(e) => {
        let def = if cfg!(windows) { "COM3".to_string() } else { "/dev/ttyUSB0".to_string() };
        tracing::warn!("Printer: PRINTER_PORT не задан ({}), используем дефолт {:?}", e, def);
        def
    }
};

    let printer = Printer::open(&port_name).map_err(|e| {
        tracing::error!(
            port = %port_name,
            error = %e,
            "failed to open printer port — check that the device is passed into the container (devices: in docker-compose.yml) and that the user is in the dialout group"
        );
        e
    })?;
    tracing::info!(
        port = %port_name,
        baud = 115_200,
        "laundry-printer: port opened (115200, 8-N-1, HW flow)"
    );

    let state = AppState {
        printer: Arc::new(Mutex::new(printer)),
    };

    let app = Router::new()
        .route("/print", post(print))
        .route("/health", get(health))
        .with_state(state.clone());

    // ── Адрес HTTP-сервера из env (в Docker: 0.0.0.0:3001) ──
    let addr = std::env::var("PRINTER_ADDR").unwrap_or_else(|_| "0.0.0.0:3001".to_string());
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    tracing::info!("laundry-printer listening on {}", addr);

    axum::serve(listener, app).await?;
    Ok(())
}
