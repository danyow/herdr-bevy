# 工作区容器：不带桌面，只提供 SSH 入口和开发工具，项目目录由宿主机按原路径挂载。
# 全程以 uid 1000 的 agent 运行；hb 和 Herdr 由 hb fleet provision 装进持久家目录。
ARG BASE_IMAGE=node:22-bookworm-slim@sha256:e9f565d32859f0cbfb52125eafe8be39390f24dac302dc3cdf566e8ba3ab21ee
FROM ${BASE_IMAGE}

# SSH、git、Python 和 .NET 运行所需的 ICU；tini 负责回收子进程。
RUN apt-get update && apt-get install -y --no-install-recommends \
      openssh-server openssh-client ca-certificates curl git python3 \
      netcat-openbsd procps less libicu72 tini && \
    rm -rf /var/lib/apt/lists/*

# 把基础镜像的 node 账户（uid/gid 1000）改名为 agent，和宿主机项目文件的属主一致。
RUN groupmod -n agent node && \
    usermod -l agent -d /agent-home -s /bin/bash node && \
    mkdir -p /agent-home /run/hostkeys /run/keys && \
    chown 1000:1000 /agent-home /run/hostkeys

COPY sshd_config /etc/ssh/sshd_config
COPY entry.sh /usr/local/bin/hf-workspace-entry
RUN chmod 0755 /usr/local/bin/hf-workspace-entry

# hc core 需要 SHELL，否则会话恢复会退回 sh；PATH 先找持久家目录中的工具。
ENV SHELL=/bin/bash HOME=/agent-home DOTNET_ROOT=/agent-home/.dotnet
ENV PATH=/agent-home/.local/bin:/agent-home/.dotnet:/usr/local/bin:/usr/bin:/bin
# /tmp 只是 1G 内存盘：程序按 TMPDIR、Claude Code 按 CLAUDE_CODE_TMPDIR 把临时文件写到持久盘，入口每次启动清空。
# SSH 会话不继承这里的 ENV，sshd_config 的 SetEnv 要写同样的值。
ENV TMPDIR=/agent-home/.cache/tmp CLAUDE_CODE_TMPDIR=/agent-home/.cache/claude-tmp
USER 1000:1000
WORKDIR /agent-home
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/hf-workspace-entry"]

# sshd 在监听即视为健康。
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
  CMD nc -z 127.0.0.1 2222
