<div align="center">

<img src="extension/icons/128.png" width="96" height="96" alt="Manga Lens logo">

# Manga Lens

**Read raw manga right in your browser. Translated on your own PC.**

**English** · [Tiếng Việt](README.vi.md)

[![CI](../../actions/workflows/ci.yml/badge.svg?branch=main)](../../actions/workflows/ci.yml)
![Version](https://img.shields.io/badge/version-0.26.3-7c5cff)
![Windows x64](https://img.shields.io/badge/Windows-x64-0078d4)
![Images stay on your PC](https://img.shields.io/badge/images-stay%20on%20your%20PC-2ea44f)
![Built with Rust + Slint](https://img.shields.io/badge/built%20with-Rust%20%2B%20Slint-dea584)

</div>

---

Manga Lens is a small personal project with one simple goal: open a comic page in a language you can't read, click **Translate**, and read it as if it had been translated all along. The original text is erased, the background is rebuilt, and the translation is drawn right where the speech bubble was.

Everything runs on your computer. There is no account, no subscription and no server in the middle. Your pages never leave your PC.

<p align="center"><img src="docs/screenshots/translate-before-after.png" width="860" alt="A Japanese comic page before and after Manga Lens translates it into English"></p>
<p align="center"><sub>A sample page drawn for this README, translated into English on a laptop with an Intel iGPU in about 25 seconds.</sub></p>

## ✨ Highlights

- **One click on the image.** Hover over a page, press **Translate**, done. Translate many images at once from the image panel.
- **Private by design.** Images never leave your machine. The text stays local too, unless you choose to plug in your own API.
- **Clean results.** Detects the text, reads it, translates it, erases the original and redraws the background before laying out the new text.
- **Fix anything by hand.** Edit any text region, compare the original with the translation, and export the page as a PNG.
- **Bring your own model.** Pick any GGUF translation model you already have, or download the default one in one click.
- **…or bring your own API.** Use OpenAI, OpenRouter, DeepSeek, Ollama, LM Studio or any OpenAI-style endpoint with your own key. Only text is sent, never the image.
- **Uses your GPU when it can.** Built for Intel, AMD and NVIDIA GPUs (Vulkan and DirectML), with a clear CPU fallback. So far tested on Intel Arc.
- **Portable.** Unzip and run. No installer, no Python, PyTorch or CUDA Toolkit to set up.

## 🔍 How it works

Two pieces work together: a **Windows app** (`MangaLens.exe`) that loads the models and keeps them in memory, and a **browser extension** (Edge, Chrome or Firefox) that picks up the image on the page and draws the translation back on top of it.

```mermaid
flowchart LR
    page["🖼️ Comic page<br/>in your browser"] -->|pixels| detect
    subgraph app["MangaLens.exe · on your PC"]
        direction LR
        detect["Find text"] --> ocr["Read text"] --> translate["Translate"] --> restore["Rebuild background"]
    end
    restore -->|text + clean image| result["✨ Translated page<br/>(and PNG export)"]
```

The translation model only sees the text of the image you are translating: no glossary, no history of earlier pages, and no content filter.

## 🚀 Getting started

> **Current version: 0.26.3.** Every change is listed in the [changelog](CHANGELOG.md).

For now, Manga Lens ships as **portable ZIP files** (no installer):

| File | What it is |
| --- | --- |
| `manga-lens-local-windows-x64-0.26.3.zip` | The portable Windows app, with the extension included in `app\dist` |
| `manga-lens-chromium-0.26.3.zip`, `manga-lens-firefox-0.26.3.zip` | The extension on its own (it still needs the app running) |
| `SHA256SUMS-0.26.3.txt` | SHA-256 checksums of the files above |

The first time you open the app, a full-window guide walks you through four short steps: language, model, extension and pairing, and a test translation. You can skip it and reopen it later from the **System** page. Here is the same journey in more detail:

1. **Unzip the whole ZIP** into its own folder and open `MangaLens.exe`. The exe is not code-signed yet, so if Windows shows "Windows protected your PC", click **More info → Run anyway**.
   > 💡 On a PC shared by several Windows accounts, unzip into a folder only you can write to, such as one inside `C:\Users\<your name>`. In a shared folder like `C:\`, other accounts could change the app's files and read your cached images and translations.
2. **Pick a translation model** on the **Model** page: **Choose a GGUF file…** if you already have one, or **Download the default model (5.6 GB)**. Choose Automatic, CPU or GPU for each step if you like, then press **Save and load models** and wait for **Ready to translate**.
3. **Load the extension** from the **Browser** page by following the steps it shows (Edge/Chrome: turn on Developer mode, then Load unpacked; Firefox: about:debugging → Load Temporary Add-on).
4. **Pair once per browser profile.** Click the Manga Lens icon in the toolbar. The app shows a **12-character code** (like `K7QM-4XPA-9RT2`); type it into the popup and press **Pair**. If the app shows no code, don't type one. Until a browser is paired, the app answers it only to be found and to pair; images and settings need a paired browser, and the extension only sends images to an app that has proven it is Manga Lens.
5. **Translate.** Open a comic page, hover over an image and press **Translate** in its corner. You can also right-click an image → **Translate image with Manga Lens**.
6. **Polish.** After translating, the **⋯** button offers **Edit text regions**, **Original text and translation**, **Download PNG** and **Translate again from the original**. The popup has **Translate visible images**, **Open the image panel** and **More options**.

Keep the app open while you read: the models stay loaded, so each page is translated without reloading anything. Closing the app shuts everything down.

**Uninstalling:** close the app and run `Uninstall.exe` in the same folder. GGUF files you picked from elsewhere are never deleted; remove the extension from your browser separately.

## 🔑 Translate with your own API

Instead of a model on your PC, the app can send the **text** (never the image, the page address or its title) to an OpenAI-style API with your key. Finding, reading and erasing text still happen on your machine, and you save about 7 GB of RAM and disk because no translation model is loaded.

1. On the **Model** page, set **Translation method** to **Your API**.
2. Pick a provider: OpenAI, OpenRouter, DeepSeek, Ollama or LM Studio (the last two run on your PC and need no key), or **Custom** for a full `/chat/completions` address (`https`, or `http` only for `127.0.0.1` / `[::1]`).
3. Enter the model name and your key, and set a **Daily token cap** if you want one (a spending limit on the provider's side is a good idea too). **Test connection** sends a fixed sample sentence to the address you typed and reports the answer, without saving your settings (the tokens it uses count toward the daily cap).
4. Before pages are translated through a new address, the app asks for your consent and tells you exactly what is sent, to whom, and how many paired browsers will translate through it.

Your key stays inside the app, encrypted with your Windows account and bound to that one address: change the address and you enter the key again. The extension never sees it; it only shows "Translating through the API: host name". **Remove key** deletes the key and turns the API off.

## 🧠 Models and hardware

<p align="center"><img src="docs/screenshots/app-models.png" width="760" alt="The Models page of the Manga Lens app: translation model, text detection, text reading and background restoration, each on Automatic, CPU or GPU"></p>

Each step uses one model, chosen on the **Model** page. Saving checks every model first (the translation model does a test translation), and only then writes the settings. If a step can't load, the app keeps your previous setup and tells you why.

| Step | Choices | Device |
| --- | --- | --- |
| Translation | Any single-file GGUF with a chat template. Default download: **Huihui Qwen3.5-9B abliterated Q4_K_M**, an uncensored build | llama.cpp b12977 (v1.1.1), Vulkan: Automatic / CPU / GPU |
| Text detection | **PP-OCRv6 small** (default) or CTD | PP: Automatic / CPU / GPU (DirectML); CTD: CPU only |
| Text reading (OCR) | **NAR R16** (default), CharSpot small, Manga OCR | NAR and CharSpot: Automatic / CPU / GPU (DirectML); Manga OCR: CPU only |
| Background restoration | LaMa, which erases the original text and rebuilds the background; can be turned off | Automatic / CPU / GPU (DirectML) |

- Each step shows the device it is really running on. If Automatic had to fall back to the CPU, the line turns yellow and says why. If you chose the GPU yourself and it can't be used, saving fails instead of quietly switching to the CPU.
- **Advanced** lets you tune the translation model's context length, maximum tokens and temperature.
- CharSpot and NAR weights are **non-commercial (CC BY-NC-SA 4.0)**.
- The ZIP already contains Python, the detection, OCR and restoration models, and llama.cpp. Only the translation model is downloaded separately or picked from your disk. Keep about 25 GB free.

## 🌐 Languages and theme

Everything lives on the **Language & theme** page and applies immediately.

| Setting | Options | Applies to |
| --- | --- | --- |
| Translate from | Japanese (the OCR models read Japanese only for now) | Every image translated afterwards |
| Translate to | Vietnamese, English, Korean, Chinese, French, German, Spanish, Thai, Indonesian | Every image translated afterwards |
| Interface language | Tiếng Việt, English | The app, `Uninstall.exe`, the popup, options, the buttons and panels on the page, error messages |
| Theme | Automatic (follows Windows), Light, Dark | The app and the extension |

The popup can change Translate from / Translate to as well, and stays in sync with the app both ways. While the app is closed, the popup remembers your choice and sends it when the app starts. The interface language can be changed in the app or on the extension's welcome page; the theme only in the app.

## 🔒 Privacy and security

- **Nothing listens on your network.** Every port binds to **127.0.0.1** only: 8767–8770 for the extension (the first free one), and 18872, 18873, 18874 and 18881 for the models, each run with its own secret key.
- **Nothing goes out on its own.** The network is used when you press Download the default model (from Hugging Face, checked against a pinned SHA-256 before use), when you use **Your API** or **Test connection** (text, never images, goes to the address you chose), and when the extension reads an image the page shows from that page's own server. No usage statistics are sent anywhere.
- **The log is boring on purpose.** The app writes an English log to `app\.runtime\logs\manga-lens.log` to help find problems: start and stop, model loading and devices, saving, pairing, API errors (only the kind of error and the HTTP code). It **never** records keys, images, text read from images, translations, prompts or page addresses, and your Windows user folder is written as `%USERPROFILE%`. At most 2 files × 1 MB, local only. Turn it off, open the folder or clear it under **System → Log**.
- **Secrets are tied to you.** API keys and the list of paired browsers are encrypted with your Windows account (DPAPI); copied to another PC or account, they can't be used.
- How to report a security problem, and what Manga Lens protects: [SECURITY.md](SECURITY.md). Rust dependencies are checked with `cargo audit` and `cargo deny` (policy in `deny.toml`).

## 💾 Data and updates

- Settings live in `app\.runtime\settings.json` (models, devices) and `app\.runtime\preferences-v2.json` (language, theme). Logs are in `app\.runtime\logs`. The result cache keeps up to 100 images or 256 MiB, and drops entries unused for 24 hours.
- Each portable folder keeps its own data. **To update:** close the old app, unzip the new version into a different folder, pick your GGUF again and reload the extension from the new folder.

## 🚧 Honest status

Manga Lens works well enough to read with every day, but it is still a work in progress:

- GPUs have only been tested on an Intel Arc 130T (32 GB RAM). NVIDIA, AMD and a clean Windows install are not tested yet.
- The exe is not code-signed.
- OCR sometimes misreads rare characters or text on busy backgrounds. The translation model may change names, and two runs can give slightly different sentences. Made-up scripts (like the one in Made in Abyss) still come out as gibberish; delete those regions in Edit text regions.
- There is no way yet to import settings from an older version.

## 🛠️ Development

Want to build it yourself or help out? [CONTRIBUTING.md](CONTRIBUTING.md) explains the layout, how to build and test, and the code rules. Security problems go privately, as described in [SECURITY.md](SECURITY.md).

| Folder | What's inside |
| --- | --- |
| `crates/core` | The Rust engine: the API for the extension, the job queue, the cache, model management |
| `crates/app` | The Slint app and `Uninstall.exe` |
| `crates/ui` | The `.slint` interface |
| `crates/sys` | The only Windows code allowed to use `unsafe` |
| `reader/` | Python workers that run the image models |
| `extension/` | The extension source, built into `dist/` |

[Third-party licenses](THIRD_PARTY.md) · [Changelog](CHANGELOG.md) · [License: AGPL-3.0-or-later](LICENSE)

---

<div align="center">

Made with care, one bubble at a time. 💬

</div>
