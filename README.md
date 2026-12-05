# Rust Code

**Rust Code** — быстрый форк OpenCode для **Windows** на **Rust** (оригинальный дизайн 1 в 1, встроенный статический бандл UI без исходников TypeScript и без Bun в рантайме).

## Что внутри
- **Нативная оболочка (`packages/rust-desktop`)**: `tao` + `wry` (WebView2) с вшитым статическим UI-бандлом (`include_dir!`), глобальным аллокатором `mimalloc` и `tokio` с `worker_threads = 2`. Никакого Electron и Bun.
- **Встроенный сервер и ядро (`packages/rust-code-server` + `packages/rust-code-core`)**: единый нативный бинарник с `mimalloc`, `reqwest` без HTTP/3 и оптимизированным SQLite (`WAL` + `cache_size = 2 МБ`).
- **Провайдеры и OAuth**:
  - **OpenCode Console (`opencode`)** — бесплатные модели из коробки + Device OAuth + API Key и **OpenCode Go**
  - **Codex Relay (`https://codex-relay.codes/v1`)** — единый API-ключ для 44 моделей (GPT-6.2/6.1/6/5.6, Claude 5.5/5, Gemini 4/3, Grok 4.7, DeepSeek v4.1, GLM 5.3, Kimi K3/K2, MiniMax M3, Qwen 3.7)
  - **OpenAI / ChatGPT Codex OAuth (PKCE и device code)**
  - **309 провайдеров и 8 414 моделей** из каталога `models.dev`, плюс Custom OpenAI-Compatible и Ollama.
- **Совместимость с базой OpenCode**: подхватывает существующие проекты, сессии, историю и токены из `%USERPROFILE%\.local\share\opencode\opencode.db`.

## Установка (Windows)
Скачайте **`RustCode-Setup.exe`** из раздела **[Releases](../../releases/latest)** и запустите установщик.

## Сборка из исходников (Windows)
```powershell
cargo test --workspace
cargo build --release --manifest-path packages/rust-desktop/Cargo.toml
cargo build --release --manifest-path packages/rust-installer/Cargo.toml
```

## Авторы
**Gemini & pelomen**  
*AI может создать отличное программное обеспечение без вас.*
