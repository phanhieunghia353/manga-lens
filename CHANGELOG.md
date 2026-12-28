# Changelog

Changes that matter to people who use Manga Lens. Versions follow `major.minor.patch`: a patch fixes, a minor adds.

## Unreleased

- On a PC without a graphics driver, the first-launch guide no longer names the "Microsoft Basic Render Driver", which draws on the processor, as a GPU.

## 0.26.3 (December 2026)

- The package no longer holds the folder names of the computer it was built on: 19 command-line launchers of Python libraries, which worked nowhere else and which the app never used, are left out, and the two programs no longer carry build paths. The release check now refuses a package with such paths.
- README and changelog say what has been tested: the GPU on an Intel Arc 130T only.

## 0.26.2 (December 2026)

- **A failing GPU no longer paints black patches on the page:** background restoration now checks every answer of the GPU against the picture. Under Automatic, a GPU that gives a wrong picture loses the page to the CPU.
- **Automatic switches to the CPU for every kind of GPU error** in text detection and text reading, such as running out of memory. Before, some errors stopped the page.
- **If you chose the GPU yourself and it stops working**, the message says that it is the GPU, in which step, and what to choose, in the language of the app.
- Thin strokes in very large text areas are no longer left out when the background is restored.

## 0.26.1 (December 2026)

- **A GPU that gives wrong numbers is noticed:** when the app starts, text detection and text reading must recognize a small test picture on the GPU, and unusable results count as a GPU failure. When a GPU finds no text on a page, it has to recognize the test picture again before the app believes it. Before, such a GPU could make a page look as if it had no text.
- **The app says when a GPU stops working:** the Models page shows that the step now runs on the CPU, and that reopening the app tries the GPU again. It also names the GPU backend (DirectML or CUDA).
- The logs now hold the reason a GPU was not used or was given up.
- After a GPU failure its memory is released before the CPU version loads.
- With your own API as the translator, the other steps show that they are loading instead of waiting for a translation model.
- At the smallest window width the Models page is no longer cut off on the right.

## 0.26.0 (December 2026)

- **Background restoration runs on the GPU** (DirectML, made for NVIDIA, AMD and Intel) and has its own choice of Automatic, CPU or GPU, like the other steps. So far it is tested on an Intel Arc 130T only, where a page takes about half the time it takes on the CPU. If you choose the GPU yourself and it can't be used, the app says so instead of switching.
- **A GPU that stops working no longer stops translation under Automatic:** text detection, text reading and background restoration redo the page on the CPU and stay there until the app is opened again.
- **NAR R16 is the default text reader** for new installations: it misread the least in our tests and runs on the GPU. Settings you saved keep their reader. Manga OCR is now shown as CPU only.

## 0.25.29 (December 2026)

- **The Translate button works in a modal dialog and in full screen:** pictures shown in a dialog a site opens over the page, or in a full-screen reader, get a button you can press. Pictures behind such a dialog are left alone.
- More exact placement of the button: boxes with paint containment and scroll bars are taken into account.
- Retrying a pairing on the welcome page while an earlier attempt is still waiting no longer leaves the page stuck.
- The release check also refuses packages with over-long names, links, private files named in another letter case, or an extension file the manifest names but the package lacks.

## 0.25.28 (December 2026)

- **The Translate button shows on more comic sites:** pictures inside a link, in a box with `display: contents`, placed with `position: absolute` or `fixed`, or shown in a dialog or in full screen are no longer taken as hidden. Galleries that wrap each page in a link (and swap it for the full-size picture on a click) work again.
- **Translate visible images** leaves the pictures under a lightbox's dark backdrop.
- Pictures that a server sends in another format than it names (WebP sent as JPEG) now translate instead of failing.
- Contributions are licensed under the GNU AGPL-3.0-or-later, like the rest of the code; the contributor license agreement is withdrawn.

## 0.25.27 (December 2026): first public release

- Source code published under the **GNU AGPL-3.0-or-later**, with a contributor license agreement for pull requests.
- README in English with a Vietnamese version.
- **New logo:** a dark tile with a mint lens, on the app, its Windows icon (now sharp at every size from 16 to 256 px) and the extension.

## 0.25 (December 2026)

- **Your own API as the translator:** OpenAI, OpenRouter, DeepSeek, Ollama, LM Studio, or any OpenAI-style address with your key. Only the text is sent, never the image. The key is encrypted with your Windows account and bound to one address; a daily token cap is optional. **Test connection** tries your settings without saving them.
- **Log for troubleshooting:** a small English log of app events (start, model loading, saving, pairing, API errors by type). It never records keys, images, text read from images, translations, prompts or page addresses. It can be turned off and cleared from the System page.
- **Interface text in both languages everywhere:** the app answers the extension in the extension's language, and every message on screen follows a language change at once, including errors already shown.
- **llama.cpp b12977** as the translation runtime (fixes a published memory-safety flaw in the earlier build).
- Many reliability and security fixes: closing the app stops everything; translations never arrive for a page you left; damaged or hostile images and files are refused safely; pairing is stricter and clearer.
- Release builds come from the exact committed source; the same commit, background payload and pinned tools give byte-identical ZIP files.

## 0.24 (November 2026)

- First version of **Your API**, with explicit consent before text is sent to a new address.
- The data folder keeps the permissions of the folder you unzip into; on shared PCs, unzip into a folder only you can write to.

## 0.23 (November 2026)

- **First-run guide** over the whole window: language, model, extension and pairing, test translation. It can be skipped and reopened from the System page.
- **Pairing with a 12-character code** shown by the app and typed into the extension, once per browser profile.
- The interface language can be changed from the extension's welcome page too.

## 0.22 (November 2026)

- **Language & theme** page: translate from, translate to (nine target languages), interface language (Tiếng Việt, English), light, dark or automatic.
- The popup and the app keep the translation languages in sync both ways.

## 0.21 (November 2026)

- **Rebuilt from scratch in Rust with Slint**: a native Windows app that owns every model process, and a new browser extension.
- Model workers only run under the app, on loopback ports, each start with its own secret.

## 0.7 – 0.20 (October – November 2026)

- Early prototypes: translating comic pages in the browser with local models (text detection, Japanese OCR, translation with a GGUF model, background restoration), the image panel for many images, region editing and PNG export.
