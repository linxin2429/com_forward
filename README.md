# com-forward 插件市场

本分支由 CI 根据版本标签生成，请勿直接修改。源码、安装与使用说明见 [main 分支](https://github.com/linxin2429/com_forward)。

```bash
# Claude Code
claude plugin marketplace add 'linxin2429/com_forward#dist'
claude plugin install com-forward@com-forward --scope user

# Codex
codex plugin marketplace add linxin2429/com_forward --ref dist
codex plugin add com-forward@com-forward
```

`plugin/service/` 是 Linux x64 本机服务的发布包，插件的会话启动钩子用它安装服务，或在没有打开的串口会话时升级服务。
