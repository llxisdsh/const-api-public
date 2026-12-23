<p align="center"><img src="docs/images/logo.png" width="68" alt=""></p>

<h1 align="center">CONST API</h1>

<p align="center">A local model gateway for Codex, Claude Code, OpenCode and other AI tools.</p>

<p align="center">
  <a href="README.md">简体中文</a> ·
  <a href="https://github.com/llxisdsh/const-api-public/releases/latest">Download</a> ·
  <a href="SOURCE.md">Build from source</a> ·
  <a href="docs/usage.md">User guide</a>
</p>

![The Claude Code configuration menu on the Use page](docs/images/use.png)

Connect your subscriptions, APIs and local models once. You can then rotate provider keys and reorder channels in CONST API.

## Getting started

The [official app](https://github.com/llxisdsh/const-api-public/releases/latest) runs on Windows, macOS and Linux. Use your own channels without signing in, or sign in to access the Model Marketplace.

This repository builds [CONST API Local](SOURCE.md). It uses only the channels you add, supports LAN sharing and has no marketplace connection.

Open Models → Add channel, then select a tool on the Use page. [See the setup guide](docs/usage.md#connections)

## Everyday use

- Drag priority numbers to order channels. Channels with the same priority can share requests.
- Keep your Codex history visible when switching providers.
- Choose a main model and assign models to individual roles in Claude Code and Claude Desktop.
- Open the same project in another tool and find a conversation by title or keyword to pick up where you left off.
- Use the web search skill when built-in search fails. Generate images, video and audio with compatible models.
- Turn on data redaction to mask recognized secrets in text before sending it upstream.

## Model Marketplace

In the official app, you can put the marketplace between a subscription and a pay-as-you-go API. When the subscription runs out of quota, the gateway tries the marketplace next.

Lower offers for the same model are more likely to be selected. An input price limit skips channels known to exceed it. Channels with unknown prices can still incur charges.

When you sign in, eligible channels are shared by default. You earn credit for successful calls and can stop sharing at any time. [Routing and billing](docs/usage.md#marketplace)

## For developers

The local API supports OpenAI Responses, Chat Completions, Anthropic Messages and Gemini. The gateway translates between protocols only when needed.

[Connect your app](docs/usage.md#api) · [Technical overview](docs/technical-overview.md) · [Report an issue](https://github.com/llxisdsh/const-api-public/issues)

## License

[MITNC-1.0](LICENSE) covers the original code and documentation in CONST API Local. It permits use, modification and commercial use except by Anthropic and the other parties listed in Section 2. Keep the notices and restrictions when redistributing. [Third-party notices](THIRD_PARTY_NOTICES.md)
