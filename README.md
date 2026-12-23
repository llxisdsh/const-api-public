<p align="center"><img src="docs/images/logo.png" width="68" alt=""></p>

<h1 align="center">CONST API</h1>

<p align="center">让 Codex、Claude Code、OpenCode 等工具共用一个本机模型网关。</p>

<p align="center">
  <a href="README.en.md">English</a> ·
  <a href="https://github.com/llxisdsh/const-api-public/releases/latest">下载客户端</a> ·
  <a href="SOURCE.zh-CN.md">从源码构建</a> ·
  <a href="docs/usage.zh-CN.md">使用指南</a>
</p>

![在「使用」页右键点击 Claude Code，打开配置菜单](docs/images/use.zh-CN.png)

把订阅、API 和本地模型接到 CONST API。以后更换服务商的密钥或调整渠道顺序，只需在这里改一次。

## 开始使用

[官方客户端](https://github.com/llxisdsh/const-api-public/releases/latest)支持 Windows、macOS 和 Linux。使用自己的渠道无需登录，登录后还可以使用模型市场。

从这个仓库构建的是 [CONST API Local](SOURCE.zh-CN.md)。它只使用你添加的渠道，支持局域网共享，不连接模型市场。

打开「模型 → 添加渠道」，接好第一个渠道后，到「使用」页点选工具。[查看接入示例](docs/usage.zh-CN.md#connections)

## 日常使用

- 拖动优先级数字，决定先用哪个渠道。同级渠道可以分担请求。
- 切换 Codex 的接入方式后，仍能看到原来的对话。
- 在 Claude Code 和 Claude Desktop 里，分别设置主模型和各个角色的模型。
- 换个工具打开同一项目，按标题或关键词找回上次的对话，接着聊。
- 工具自带的搜索失效时，可以用内置技能补搜。接入相应模型后，还能生成图片、视频和音频。
- 开启数据脱敏，在发送前遮盖文本中识别出的密钥等敏感信息。

## 模型市场

在官方客户端里，可以把市场排在订阅和按量付费的 API 之间。订阅额度用完后，就会先尝试市场。

同一模型有多家报价时，低价渠道更容易被选中。输入单价上限会跳过已知超价的渠道，价格未知时仍可能收费。

登录后，符合条件的渠道默认共享，按成功调用结算。你可以随时停止共享，继续自己用。[路由和账单](docs/usage.zh-CN.md#marketplace)

## 开发者

本机 API 支持 OpenAI Responses、Chat Completions、Anthropic Messages 和 Gemini，优先沿用原协议，按需转换。

[接入自己的程序](docs/usage.zh-CN.md#api) · [技术说明](docs/technical-overview.zh-CN.md) · [反馈问题](https://github.com/llxisdsh/const-api-public/issues)

## 许可

CONST API Local 的原创代码和文档采用 [MITNC-1.0](LICENSE)。除第 2 条列明的 Anthropic 等主体外，个人和企业可按条款使用、修改和商用。再分发时须保留许可声明和相关限制。[第三方声明](THIRD_PARTY_NOTICES.md)
