# Security policy

## Reporting a vulnerability

Please report security problems **privately**, not in a public issue: use GitHub's **Report a vulnerability** button on the Security tab of this repository. Include the Manga Lens version, the steps to reproduce, and what an attacker could gain.

You will get an answer as soon as possible. Manga Lens is a one-person project, so please allow some days. Once a fix is released, the report can be made public, with credit to you if you wish.

## Supported versions

Only the latest release gets security fixes.

## What Manga Lens protects

- **Your pages stay on your PC.** Images are never sent anywhere. Text read from images leaves your PC only if you turn on *Your API*, and then only to the provider you chose.
- **Nothing listens on your network.** Every port binds to loopback (`127.0.0.1`) only.
- **Only your paired browser can use the app.** Before pairing, the app answers a browser only so it can be found and paired. The extension and the app pair once with a code shown in the app; every request after that is authenticated and encrypted, and the extension only sends images to an app that has proven it is Manga Lens.
- **Secrets stay encrypted.** API keys and the list of paired browsers are encrypted with your Windows account (DPAPI).
- **Downloads are pinned.** The default translation model is checked against a pinned SHA-256 hash before use; the files of each release are listed with their SHA-256 hashes.
- **The log holds no private data.** No keys, images, text from images, translations, prompts or page addresses.

## Out of scope

- Another program already running on your PC with your Windows account: it can read what you can read.
- GGUF model files you choose yourself: Manga Lens loads them with llama.cpp and never runs anything the model writes, but it does not scan them for malware. Download models from sources you trust.
