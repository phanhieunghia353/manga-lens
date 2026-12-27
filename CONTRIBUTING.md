# Contributing to Manga Lens

Thanks for your interest! Manga Lens is a small personal project, so issues and pull requests are read by one person; please be patient.

## Before you start

- **Bugs:** open an issue with your Windows version, the Manga Lens version, what you did, what you expected and what happened. The log in `app\.runtime\logs\manga-lens.log` helps; it never contains keys, images or text from your pages, but read it before you attach it.
- **Security problems:** do not open a public issue. See [SECURITY.md](SECURITY.md).
- **Larger changes:** open an issue first to talk about the idea, so your time is not spent on something that will not be merged.

## Project layout

| Folder | What's inside |
| --- | --- |
| `crates/core` | The engine: the loopback API for the extension, pairing, the job queue, the cache, settings, model management |
| `crates/app` | The Slint app (`MangaLens.exe`) and `Uninstall.exe` |
| `crates/ui` | The `.slint` interface and its translations |
| `crates/sys` | The only Windows code allowed to use `unsafe`; each block carries a `SAFETY:` comment |
| `reader/` | Python workers that run the image models (text detection, OCR, background restoration) |
| `extension/` | The browser extension (Chromium and Firefox), built into `dist/` |
| `ui-kit/` | Design tokens, fonts and icons shared by the app and the extension |
| `tests/` | Extension, Python and release tests; Rust tests live next to each crate |

## Building and testing

You need Rust (the version pinned in `rust-toolchain.toml`), Node.js 22.9 or newer, Git, and Python 3.12 with NumPy, Pillow, OpenCV and PyTorch for the Python tests (`python -m pip install --only-binary :all: --extra-index-url https://download.pytorch.org/whl/cpu -c packaging/requirements-windows.lock.txt numpy pillow opencv-python torch`).

The models, the Python runtime and llama.cpp are not in the repository: they come with the portable release. To try a change in the real app, build `MangaLens.exe` with `cargo build --release --locked -p manga-lens-app` and put it in place of the one in an unzipped release of the same version; load the extension from `dist/` after `node scripts/build.mjs`.

```powershell
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
node scripts/build.mjs
npm test
python -X utf8 -m unittest discover -s tests
```

GitHub runs the same checks on every pull request (`.github/workflows/ci.yml`). Every check must pass before a change is merged. Builds always use `--locked`; adding or upgrading a dependency is a change of its own and needs a reason.

## Code rules

Enforced by the lint settings in `Cargo.toml` and `clippy.toml`:

- No `unwrap`, `expect`, `panic!`, `todo!` or `dbg!` outside tests.
- No `#[allow(...)]` to silence a lint; when one is truly needed, use `#[expect(lint, reason = "...")]`.
- No lossy `as` casts; use `try_from` and handle the error.
- `unsafe` is forbidden outside `crates/sys`.

Followed by convention and checked in review:

- Errors are typed (`thiserror`) and never swallowed silently.
- In `crates/sys`, one unsafe call per block, wrapped in a safe function with a `SAFETY:` comment.
- No blocking work on the async runtime; long tasks can be cancelled and have a timeout.
- Tests never open a port outside loopback (`127.0.0.1` / `[::1]`).
- Interface text lives in the text catalogs (`crates/core/src/text`, `crates/ui/translations`, `extension/text`), one file per language; code refers to keys.

Write code that is easy to read: short functions, clear names, and comments that explain why, not what changed.

## License

Manga Lens is licensed under the [GNU AGPL-3.0-or-later](LICENSE). By sending a contribution, you agree that it is licensed under the same terms, and you confirm that it is your own work or that you have the right to submit it under this license. You keep the copyright in your work.
