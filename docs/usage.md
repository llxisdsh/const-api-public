# User guide

[README](../README.en.md) · [简体中文](usage.zh-CN.md) · [Build Local from source](../SOURCE.md)

[Releases](https://github.com/llxisdsh/const-api-public/releases/latest) hosts the official desktop app. Choose the `.exe` for Windows, the `.dmg` for your Mac’s processor or the `.AppImage` for Linux. On macOS, move the app to Applications before opening it.

Building from source gives you CONST API Local. The setup steps below work in both editions. Only the official app includes the [marketplace and input price limit](#marketplace).

<a id="connections"></a>
## Connect your first tool

1. Open Models → Add channel. A channel is a source of models, such as a subscription, an API or a local inference server.
2. Sign in to the provider or enter its API key, then check that the channel is enabled. Model tests and full checks send real requests and may use your quota.
3. On the Use page, wait for “API running” and click an installed tool. CONST API configures it on first launch. If the tool was already open, restart it.

![The Add Model Channel dialog showing account subscriptions and the Custom and LAN sharing tabs](images/supply.png)

<details>
<summary>Which channels can I add?</summary>

- Official lists subscriptions such as OpenAI, Claude, Antigravity and GitHub Copilot, along with APIs such as Gemini, DeepSeek, Azure OpenAI and OpenRouter.
- Custom accepts compatible API endpoints, including local servers such as Ollama, LM Studio and vLLM.
- LAN sharing connects to models shared by another computer on your network.

Available models and features depend on the provider, plan and permissions. Check that your provider permits your intended use. In a source build, Antigravity sign-in and token refresh require [additional OAuth configuration](../SOURCE.md).

</details>

<details>
<summary>Where can I find more tools and change their settings?</summary>

The Use page includes Codex, Claude Code, Claude Desktop, VS Code, OpenCode, WorkBuddy, Gemini CLI, Cline and TRAE. Click the “+” at the end to show more tools. [Browse the tool catalog](../client/src/toolCatalog.ts)

Right-click a tool and select More to see its settings. For example, Claude lets you choose a model for Main and for each role.

Before switching editions, disconnect the tool in the current edition and reconnect it in the other. The action in the right-click menu depends on the tool.

- Remove configuration clears the connection settings managed by CONST.
- Codex, Claude Code, Claude Desktop and Gemini CLI offer Restore official defaults. This can reset custom gateway or model settings. Back up any settings you want to keep and review the changes in the confirmation dialog.

</details>

Keep CONST API running while you use your tools. Closing the window leaves it in the system tray or menu bar. Choose Quit there to stop the gateway.

## Channel order and model selection

Drag the priority numbers on the Models page. The gateway tries channels in order, using those that can serve the requested model. Drop a local channel onto another channel’s number to give them equal priority and share requests.

Compatible model fallback is off by default. When enabled, it allows a different model from the compatibility list only if the requested model is unavailable. Leave it off if you need a specific model.

<a id="marketplace"></a>
## Marketplace and price limits

Before you sign in, the official app uses only your own channels. Once signed in, drag the CONST Model Marketplace to the position you want. Marketplace requests pass through the platform and the selected supplier. Provider credentials stay on the supplier’s device.

- Put a subscription above the marketplace to use it first. The marketplace can select your own shared channels below it. Those requests follow marketplace billing rules.
- The marketplace considers price and service quality. It favors lower offers under similar conditions and tries to keep active conversations on the same channel.
- Set an input price limit under Use → Settings to skip channels known to exceed it. The limit covers your channels, marketplace offers and fallback models. For your own channels, the app multiplies the reference input price by the channel multiplier. Channels with unknown prices remain eligible, so a limit of 0 can still incur charges.
- Eligible channels are shared by default when you sign in. Open a channel’s details to change your offer or stop sharing. You can keep using the channel yourself.

Check Use → My usage log for marketplace requests and Account → Billing for charges and earnings. Calls made directly through your own channels appear in Models → My channel logs. Your provider may charge for these calls even though they do not appear on your marketplace bill.

## Built-in skills

Under Use → Settings → Built-in skills, select the skills and tools you want. Reconfigure the tool and start a new chat. The switches only control skill installation and removal. Each skill includes examples and manual setup instructions.

- Web Search can take over when a tool’s own search fails. The search service and any supplier handling the search can see the query.
- Media generation uses compatible models to create images, video, speech and music. Available operations depend on the channel.
- Continue across tools finds local conversations by title or keyword in the same project folder. The current model may receive the contents of a conversation you open.

Try opening the same project in another tool and asking it to find a previous discussion.

> Find the Claude Code chat titled "Login timeout" and tell me where we left off.

<a id="api"></a>
## Connect through the API

Open Use → Connection Guide. Copy the address for your tool’s protocol and the local API key. Enter the provider’s key only in the channel settings. The examples below use Local’s default port, `38789`. The official app defaults to `38787`.

| Protocol | Base URL | Common path |
| --- | --- | --- |
| OpenAI Responses | `http://127.0.0.1:38789/v1` | `/responses` |
| OpenAI Chat Completions | `http://127.0.0.1:38789/v1` | `/chat/completions` |
| Anthropic Messages | `http://127.0.0.1:38789/anthropic` | `/v1/messages` |
| Gemini | `http://127.0.0.1:38789/gemini` | `/v1/models/{model}:generateContent` |

List models with your local key and copy a model ID from the response. In Windows PowerShell you can use `curl.exe`.

```sh
curl http://127.0.0.1:38789/v1/models -H "Authorization: Bearer <local-api-key>"
```

## LAN sharing and data

Open Models → LAN sharing, select the models to share and assign a separate key and usage limit to each member. Use the address shown in the panel. The default connection uses HTTP. Keep it on a trusted network and away from the public internet.

Data redaction masks recognized access keys, PEM private keys and explicitly labeled contact emails in text before sending it upstream. It does not inspect attachments.

## Troubleshooting

| Symptom | What to check |
| --- | --- |
| API stopped | Check the listening address under Use → Settings and whether another process is using the port. |
| Invalid key | Check the local key. If you changed it, reconfigure and restart the tool. |
| No available channel | Check the model ID, channel status, quota and required capabilities. Chat support alone does not imply image generation or tool support. |
| Missing Codex chats | Check that Codex is using its original session directory, then reconfigure Codex through CONST to sync the session index. |

The official app stores data in `~/.const-api` and Local uses `~/.const-api-local`. Both directories can contain credentials and tool backups. When [reporting an issue](https://github.com/llxisdsh/const-api-public/issues), include your edition, version, OS, steps to reproduce and a redacted error. Keep the full directory private.
