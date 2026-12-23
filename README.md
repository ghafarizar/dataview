# Dataview

A desktop client for databases, NATS, S3 storage and HTTP requests, in one window. It is written in
Rust and draws with [GPUI](https://www.gpui.rs), so there is no browser inside.

![A query on PostgreSQL with its result below](docs/screenshot.png)

| Works with | What you can do |
| --- | --- |
| **PostgreSQL**, **ClickHouse**, **Scylla** | Browse the schema, run queries, edit rows, look at query plans |
| **Redis**, also Cluster and Sentinel | Scan keys, edit values, set expiry, run commands |
| **NATS** | Publish, subscribe, request, JetStream, key-value and object buckets |
| **S3**, MinIO and others like it | Browse, upload, download, copy, sync, share links |
| **HTTP** | Send requests and read the responses |

- [Install](#install)
- [Features](#features)
- [Keyboard shortcuts](#keyboard-shortcuts)
- [Where your data is kept](#where-your-data-is-kept)
- [Build it yourself](#build-it-yourself)
- [Make a release](#make-a-release)
- [Known limits](#known-limits)
- [Licence](#licence)

## Install

Download a file from the **Releases** page of this repository.

| System | File | How |
| --- | --- | --- |
| Ubuntu 22.04 or newer | `dataview-ubuntu-x64.deb` | `sudo apt install ./dataview-ubuntu-x64.deb` |
| Ubuntu, without installing | `dataview-ubuntu-x64` | `chmod +x dataview-ubuntu-x64`, then run it |
| Windows 10 or newer | `dataview-windows-x64.exe` | Run it, there is no installer |
| macOS on Apple silicon | `dataview-macos-arm64.zip` | Unpack it and move Dataview to Applications |

The programs are not signed:

- **Windows** may show "Windows protected your PC". Click **More info**, then **Run anyway**.
- **macOS** refuses the first start. Go to **System Settings > Privacy & Security** and click
  **Open Anyway**.

**The macOS version is untested.** Development happens on Ubuntu.

To check a download, compare it with `SHA256SUMS.txt` from the same release.

A graphics card is not required. Without one, Dataview uses software drawing, which is slower.

## Features

### Connections

- Connect directly, with TLS (also with your own CA file), or through an SSH tunnel. The SSH server
  has to be in your `known_hosts` file. If it is not, Dataview shows its key and the `ssh` command
  to accept it.
- Sort connections into folders, also nested, by dragging them.
- Mark a connection as **read-only** to protect it from changes.
- **WireGuard:** the shield at the top brings a tunnel up or down by its name, like
  `wg-quick up <name>`. The tunnel works for all connections. It needs WireGuard on your computer
  with the tunnel already set up, and the system asks for your password each time.

### PostgreSQL, ClickHouse and Scylla

- **Schema:** the sidebar lists tables, views, functions, types and so on. Each one has a
  **Structure** page, with columns, indexes and the statement that creates it, as far as the
  database has them.
- **Editor:** colors, suggestions while you type or with Ctrl+Space, and a formatter.
- **Saved queries** belong to a connection and are plain `.sql` or `.cql` files. Open tabs come back
  at the next start.
- **Transactions (PostgreSQL):** save every statement right away, or commit by hand. An open
  transaction rolls back after one minute without a statement, so that it does not keep locks.
- **Query plans:** run a query with `EXPLAIN` or `EXPLAIN ANALYZE` to see it as a diagram and as
  text. On PostgreSQL, what the statement changed is rolled back. Scylla has no `EXPLAIN`, but
  **Trace** shows what each node did. Tracing really runs the statement, and Scylla cannot undo it.

### Tables

- Select a block of cells like in a spreadsheet, and copy it to one or paste from one.
- Double-click a cell to edit it. Duplicate, add or delete rows, or set cells to NULL.
- **Nothing is saved until you click Review and save**, which shows the exact statements first.
- Query results can be edited too, if the query reads one table and includes its whole primary key.
  Results of joins, `GROUP BY` and `DISTINCT` are read-only.

How safe a save is depends on the database:

| Database | Saving several changes |
| --- | --- |
| PostgreSQL | One transaction: all of them or none |
| Scylla | One logged batch, cannot be rolled back. Tables with counters are saved one by one |
| ClickHouse | One by one, cannot be rolled back. It has no unique keys, so a change is refused unless it matches exactly one row |

### Redis

- Scan keys by pattern and edit strings, hashes, lists, sets, sorted sets and JSON documents.
  Streams can be read, and their entries deleted.
- Set the expiry of a key, rename or delete it.
- A console for any other command.

### NATS

- Subscribe to subjects and watch messages live, publish, and send requests.
- Look into JetStream streams, their consumers and messages.
- Edit key-value buckets and see the history of a key. Browse and download from object buckets.

### S3

- Browse buckets and folders, and preview files.
- Upload and download files or whole folders, copy, move and delete.
- Sync a folder to or from your disk, and make links to share a file.

### HTTP

- Parameters, headers, form data with files, and JSON, XML, HTML, JavaScript or plain text bodies.
- Bearer token, basic auth or API key.
- Paste a cURL command to import it, or copy a request as cURL.
- JSON and XML responses are laid out, and HTML has a simple preview.
- Requests can be saved in the sidebar.

## Keyboard shortcuts

On macOS, use Cmd instead of Ctrl, except for Ctrl+Space.

| Where | Keys | What |
| --- | --- | --- |
| Editor | Ctrl+Enter | Run the selection, or the statement at the cursor |
| | Ctrl+Space | Suggestions |
| | Ctrl+Shift+F | Format |
| | Ctrl+S, Ctrl+Shift+S | Save, save elsewhere |
| Table | Drag, Shift+click, Shift+arrows | Select a block of cells |
| | Click, Ctrl+click on row numbers | Select whole rows |
| | Ctrl+A | Select everything |
| | Ctrl+C, Ctrl+Shift+C | Copy the cells, or their whole rows |
| | Ctrl+V | Paste cells |
| | Ctrl+D | Duplicate the selected rows |
| | Enter, F2 or double-click | Edit a cell |
| Everywhere | F11 | Full screen |
| | Ctrl+Q | Quit |

## Where your data is kept

Dataview has no account and no telemetry. It connects only to the servers you give it.

| What | Where |
| --- | --- |
| Passwords of connections | The keyring of your system |
| Connections, saved HTTP requests, open tabs, theme, saved queries | The settings folder below |

| System | Settings folder |
| --- | --- |
| Linux | `~/.config/dataview/` |
| Windows | `%APPDATA%\dataview\` |
| macOS | `~/Library/Application Support/dataview/` |

> **Careful:** HTTP requests are stored as plain text, **with their tokens and passwords**. So are
> queries. On Linux and macOS, other users cannot read these files. Do not share this folder.

Set `DATAVIEW_CONFIG` to the path of another file to use separate settings, for example to try
something out:

```bash
DATAVIEW_CONFIG=/tmp/trial.json dataview
```

## Build it yourself

You need [Rust through rustup](https://rustup.rs). It picks the right version by itself, from
`rust-toolchain.toml`. The first build takes several minutes, because it compiles about 700
libraries.

### Ubuntu

```bash
sudo apt install build-essential clang cmake pkg-config libfontconfig-dev libfreetype-dev \
  libxkbcommon-dev libxkbcommon-x11-dev libxcb1-dev libx11-xcb-dev libwayland-dev libssl-dev libdbus-1-dev
cargo run --release
```

The program is then at `target/release/dataview`. It fits your own computer, but may not start on
others.

For files to give to others, use the script below. It needs only
[Docker](https://docs.docker.com/engine/install/ubuntu/), and builds on Ubuntu 22.04 with the less
common libraries linked in. The files, including the `.deb`, are then in `target/dist/`.

```bash
packaging/ubuntu/build.sh
```

### Windows

Install the [Visual Studio Build Tools](https://visualstudio.microsoft.com/downloads/) with
**Desktop development with C++**. That includes the Windows SDK, which is needed to compile the
shaders. Then run:

```powershell
cargo build --release
```

The program is then at `target\release\dataview.exe` and needs no other files.

### macOS

Install the command line tools with `xcode-select --install`, then run:

```bash
packaging/macos.sh
```

`Dataview.app` is then in `target/dist/`. The script leaves the shaders to be compiled when the app
starts, because compiling them beforehand needs the full Xcode.

### While developing

```bash
cargo run
```

| Folder | What is in it |
| --- | --- |
| `src/db/` | One file per server type |
| `src/view/` | What a tab shows |
| `src/app.rs` | The window: sidebar, tabs, folders |
| `src/grid.rs` | The table |
| `src/text.rs`, `src/complete.rs`, `src/format.rs` | The editor, its suggestions and the formatter |
| `packaging/` | Scripts that build the files of a release |

## Make a release

GitHub Actions builds the files for all three systems, see `.github/workflows/release.yml`.

1. Set the new `version` in `Cargo.toml`. Run `cargo build` once, so that `Cargo.lock` gets it too,
   and commit both files.
2. Push a tag with the same version:

   ```bash
   git tag v0.1.0
   git push origin v0.1.0
   ```

3. Wait for the **Release** workflow under **Actions**. It makes a **draft** that only people with
   write access can see. If the macOS build fails, the draft comes without it.
4. Try the files, then click **Publish release**.

To see if everything still builds without making a release, open **Actions > Release** and click
**Run workflow**. The files are then attached to that run.

## Known limits

- S3 cannot copy objects above 5 GB within the storage.
- Two windows with the same settings overwrite each other's list of open tabs.
- SSH servers that use host certificates are not supported.
- There are no automated tests yet.

## Licence

[MIT](LICENSE). Releases also contain the licence texts of all libraries, in
`THIRD-PARTY-LICENSES.txt`.

The icons are from [Lucide](https://lucide.dev) and [Simple Icons](https://simpleicons.org), see
[assets/icons/LICENSE](assets/icons/LICENSE). PostgreSQL, ClickHouse, Scylla, Redis and NATS are
trademarks of their owners. This project is not affiliated with any of them.
