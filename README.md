# SQL for MongoDB

[![Built with AI](https://img.shields.io/badge/Built%20with-AI-blueviolet)](https://github.com/features/copilot)

Write SQL, run it on MongoDB (as aggregation pipelines), see rows. The web app is a Rust binary with the compiled React UI embedded.

For everyday usage, see the [User Guide](USER_GUIDE.md).

## Web app

Build and run the web app with the platform script:

    # Linux / WSL
    sh run.sh --uri mongodb://localhost:27017 --db demo

    # Windows Command Prompt
    run.bat --uri mongodb://localhost:27017 --db demo

To build without immediately starting the server, use `sh build.sh` on Linux/WSL or `build.bat` on Windows. The executable is written to `backend/target/release/` (`sqlmongo` on Linux, `sqlmongo.exe` on Windows). Optional demo data can be loaded with `--seed`:

    sh run.sh --uri mongodb://localhost:27017 --seed

Open <http://127.0.0.1:8080> after the server starts. The app remains available through the embedded UI, or during development with `cd frontend && npm run dev`.

## GitHub releases

The project is licensed under [GPL-3.0-only](LICENSE).

Pushing a version tag such as `v0.1.0` triggers the GitHub Actions release workflow. It builds:

- Windows and Linux web/server bundles, including the executable and user documentation.
- Windows MSI and NSIS desktop installers, and a Linux Debian package.

The workflow attaches all artifacts to a GitHub Release with generated release notes. See `.github/workflows/release.yml` for its implementation. Ensure the repository's Actions setting allows workflows to create releases.

## Desktop app

Install the Tauri prerequisites for your platform, then from `frontend` run `npm install`, `npm run tauri dev` to develop or `npm run tauri build` to create a native installer/bundle. The desktop app uses the same frontend and starts its own API on `127.0.0.1:18080`; the web app continues to use its separately configured server.

### Linux and WSL (Ubuntu)

Build from an Ubuntu/WSL shell. In WSL, keep the checkout in the Linux filesystem (for example, under `~/src`) for faster builds. Install the Linux desktop build dependencies and Rust:

    sudo apt update
    sudo apt install -y build-essential curl wget file libssl-dev libxdo-dev libwebkit2gtk-4.1-dev librsvg2-dev
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
    source "$HOME/.cargo/env"

Install Node.js 22 (or another version supported by Vite 8), then build a Debian package:

    cd ~/src/sqlmongo/frontend
    npm ci
    npm run tauri build -- --bundles deb

The `.deb` package is created under `frontend/src-tauri/target/release/bundle/deb`. To build the web backend instead, run `sh build.sh` from the repository root; the Linux executable is written to `backend/target/release/sqlmongo`. WSLg is required to launch the Linux desktop app with a graphical window from WSL. To use the saved-connection vault on Linux, a Secret Service provider must be available in the user's session.

Supported: SELECT [DISTINCT], expressions/functions, JOIN / LEFT JOIN / RIGHT JOIN (first join) / CROSS / comma joins / USING,
WHERE (=, <>, <, IN, BETWEEN, LIKE, REGEXP, IS NULL, AND/OR/NOT), GROUP BY, HAVING, COUNT/SUM/AVG/MIN/MAX/COUNT(DISTINCT)/GROUP_CONCAT,
ORDER BY, LIMIT/OFFSET, SHOW TABLES, SHOW DATABASES, DESCRIBE coll, USE db. Read-only.
Array support: `ARRAY_FIND(array_field, 'key', value[, 'member'])`, `ARRAY_FILTER(...)`, `ARRAY_ANY(array_field, predicate)`, and `UNNEST(array_field) AS alias` (including `LEFT JOIN UNNEST(...)`).
Not supported: recursive CTEs, LATERAL subqueries, UNION, FULL JOIN, window functions, writes.
`IS NULL` treats null, missing fields, and empty arrays (`[]`) as null; `IS NOT NULL` excludes all three.
Nested fields: `address.city` (or `u.address.city`). Use backticks for odd names. With several tables, qualify columns with an alias.
On Linux, saved connection credentials use the Secret Service API, so a Secret Service provider (such as GNOME Keyring) must be available in the user's session. Windows uses Windows Credential Manager. The vault is not currently supported on macOS.

Listens on 127.0.0.1 only by default (--addr to change); it holds your Mongo credentials, so do not expose it.

Connection strings can be saved in the UI vault on Windows and Linux. Credentials are kept in Windows Credential Manager or the Linux Secret Service; the vault index contains only connection names and database names. Connection status masks the complete URI authentication section. Right-click a collection to browse its documents with pagination or insert a `SELECT *` query into the editor.
