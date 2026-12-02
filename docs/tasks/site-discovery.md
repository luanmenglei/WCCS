# 免固定 IP 的赛场客户端

通过受控渠道取得赛场专用客户端 ZIP 并与发布方核对 SHA-256 后，工作人员在选定 Windows 10 x64 设备上解压，用管理员终端运行 `install.cmd`。脚本安装服务、逐机生成身份，并为该服务的可执行文件开放 UDP 48731 入站。管理端开启注册窗口并发送发现通知，初次申请由管理员核对机器名和来源 IP 后批准。普通比赛账户和桌面准备沿用原有赛前流程。

制作干净基础镜像时运行 `install.cmd -PrepareImage`，随后直接关机捕获。这样每台克隆机在下次启动时产生自己的身份。单机已运行普通安装后，请从干净基线制作镜像。需要预初始化比赛账户的母机使用[已有封装流程](image-deployment-field-guide.md)，目标配置的 server 可填写 `https://wccs-site.invalid`。已有固定入口身份迁入新信任域时需重新注册。

## 签发与打包

工具为 `scripts/site-tool.py`，需要 Python 3.11+。签发端使用 OpenSSL 3，Windows 可使用 Git for Windows 自带版本。下面从仓库根目录执行，各输出目录和 ZIP 使用新名字。

```sh
python scripts/site-tool.py init-ca --output secrets/site-authority
python scripts/site-tool.py issue-server --authority secrets/site-authority --output secrets/site-server --admin-name admin.contest.example
```

将示例管理域名换成管理员浏览器使用的名称。也可以在确定 IP 后用 `--admin-name` 加入管理端 IP。客户端只校验固定服务名，无需解析该名称。签发工具将 CA 和叶证书材料写入不同的私有目录。CA 私钥离线保存；服务端仅部署叶证书和对应私钥；分发包只嵌入公开 CA。每次续签使用原 CA 和新的服务器输出目录。

```powershell
pwsh -NoProfile -File scripts/build-client.ps1 -Version 0.3.0-site.1 -PowerShellRuntime $PSHOME -Output artifacts/site/client-base.zip
python scripts/site-tool.py bundle-client --client artifacts/site/client-base.zip --ca secrets/site-authority/ca.crt --output artifacts/site/WCCS-site-client.zip
```

构建机的 PowerShell 运行时须为项目固定的 7.6.9 x64。分发最后一条生成的 ZIP。实际材料位于 Git 忽略目录，部署方应通过自己的受控渠道备份与交付；持有赛场客户端包的人可以读取公开 CA。

## 服务器与机房

1. 将 `server.crt`、`server.key` 安装到 Linux Nginx 现有 TLS 路径，私钥仅部署账户可读。在使用这张证书的 HTTPS 虚拟主机中加入 `wccs-site.invalid` 别名，保留管理员实际使用的入口。管理台证书、浏览器地址和 WCCS 配置的 origin 需匹配。执行 `nginx -t`，成功后重载。数据库、单活动控制器和换机隔离沿用[切换手册](server-cutover.md)。
2. Windows 安装脚本在服务首次启动前设置服务 SID，以便仅对该服务应用发现入站规则。[Windows 服务防火墙规则](https://learn.microsoft.com/windows/security/threat-protection/windows-firewall/create-an-inbound-port-rule)。放通服务器到目标客户端 UDP 48731，以及客户端到服务器 TCP 443。多网卡时，通知的源 IP 需要能提供该赛场的 HTTPS 服务。
3. 在「注册审核 → 发现机房客户端」输入 CIDR 并点击「按网段发现」。例如知道现场一台机器是 10.20.7.31、掩码为 /16，就可以输入 10.20.7.31/16；页面显示实际扫描的 10.20.0.0/16 和 65,534 个目标。无需提前建座位表，也可一次覆盖多个机房。页面以每批最多 256 个地址发送，可停止后续批次。/31 使用两个地址，/32 仅发一个地址。服务器命令行也可以使用以下入口，网段和源地址换成本场实际值。

```sh
python3 scripts/site-tool.py announce --network 192.0.2.0/24 --source 192.0.2.10 --rounds 6 --interval 30
```

4. 在「机房与座位」创建机房并填写机器名前缀，例如 503。保存包含 41 号的布局后，已批准的 503-041 会在首次认证心跳时关联到 41 号，IP 尾号可以不同。暂时不知道该机房独占哪一段时，留空机房专属网段。注册审核与地址变化核对分别处理。
5. “已发送”表示通知已交给本机网络。用新增申请、最新心跳和控制连接确认实际上线。晚开机的机器可再次通知。已发现客户端会记住上次验证的地址，并在重启后直接重试。服务器变更 IP 时从新地址重发。客户端优先保留仍然就绪的旧控制器，接管前先隔离旧主机。
6. 客户端随包信任一个赛场 CA。收到通知后，先用该 CA 和固定服务名建立 TLS 连接，匿名读取就绪接口，核验成功后才更新本地地址。随后的 HTTPS 和 WSS 连接分别验证服务端证书。教学离线、断线撤销当轮控制、重新授权和设备凭据审核沿用原规则。诊断入口 `--setup-status` 的 `discovered_ipv4` 显示最近验证的地址。

该信任机制防止其他机器仅凭复制客户端包冒充服务器。拥有本机管理员权限的人仍可修改该机的软件和信任配置。CA 泄露或需要更换赛场时，按新信任域重新交付客户端与注册材料。
