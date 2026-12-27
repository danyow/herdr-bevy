# 从固定 Node 基础镜像安装 Agent 工具；最终图形镜像只复制运行所需内容。
ARG WORKSPACE_IMAGE=node:22-bookworm-slim@sha256:e9f565d32859f0cbfb52125eafe8be39390f24dac302dc3cdf566e8ba3ab21ee
ARG DESKTOP_IMAGE=lscr.io/linuxserver/chromium@sha256:ff1b8235e20367c3b660d31892e14428687df75e2d62e274b7d8d40cf5537108
ARG HC_VERSION=0.1.21

# 固定 ttyd 源码和摘要，在同一基础镜像中编译网页终端。
FROM ${DESKTOP_IMAGE} AS terminal-build
RUN apt-get update && apt-get install -y --no-install-recommends \
      build-essential cmake curl libjson-c-dev libuv1-dev libwebsockets-dev && \
    rm -rf /var/lib/apt/lists/*
# 上游空 WebSocket 消息会使进程崩溃，编译前先忽略空消息。
RUN set -eu; \
    curl -fsSL -o /tmp/ttyd.tar.gz https://codeload.github.com/tsl0922/ttyd/tar.gz/2922cb89f518bae4d0fcf4d757a7419638fc71fc; \
    echo 'c9d926236ae429e61927eabf5a3c6b03f48be5e8c4c414ee51952b9061bbc835  /tmp/ttyd.tar.gz' | sha256sum -c -; \
    mkdir /build && tar -xzf /tmp/ttyd.tar.gz -C /build --strip-components=1; \
    test "$(grep -c 'case LWS_CALLBACK_RECEIVE:' /build/src/protocol.c)" = 1; \
    sed -i '/case LWS_CALLBACK_RECEIVE:/a\      if (len == 0) return 0;' /build/src/protocol.c; \
    cmake -S /build -B /build/out -DCMAKE_BUILD_TYPE=Release; \
    cmake --build /build/out --parallel 2

FROM ${WORKSPACE_IMAGE} AS workspace
ARG HC_VERSION

# 安装 SSH、开发工具和固定版本的 Codex、Claude Code。
RUN apt-get update && apt-get install -y --no-install-recommends \
      openssh-server openssh-client ca-certificates curl git python3 \
      netcat-openbsd procps libicu72 && \
    rm -rf /var/lib/apt/lists/* && \
    npm install -g @openai/codex@0.169.0 @anthropic-ai/claude-code@2.1.325

# 从 Herdr 官方发布清单安装固定 hc 版本，并由安装器校验 SHA-256。
RUN HC_VERSION="$HC_VERSION" HC_INSTALL_DIR=/usr/local/bin \
    sh -c 'curl -fsSL https://releases.herdr.dev/core/install.sh | sh'

FROM ${DESKTOP_IMAGE}

# 在 LinuxServer 镜像中建立固定的 Agent 账户，并让图形与 Agent 共用 UID 1000。
RUN apt-get update && apt-get install -y --no-install-recommends \
      openssh-server openssh-client ca-certificates curl git python3 \
      netcat-openbsd procps libwebsockets-evlib-uv && \
    rm -rf /var/lib/apt/lists/* && \
    if ! getent group 1000 >/dev/null; then groupadd -g 1000 workspace; fi && \
    useradd -o -u 1000 -g 1000 -d /agent-home -s /bin/bash agent && \
    passwd -d agent && groupmod -o -g 1000 abc && usermod -o -u 1000 abc && \
    usermod -G users abc && \
    mkdir -p /run/sshd /agent-home /workspace && \
    chown 1000:1000 /agent-home /workspace /app /defaults

# 让 agent 成为 UID 1000 的首选名称，避免终端显示浏览器账户。
RUN python3 -c "from pathlib import Path; p=Path('/etc/passwd'); lines=p.read_text().splitlines(); agent=next(x for x in lines if x.startswith('agent:')); lines.remove(agent); lines.insert(next(i for i,x in enumerate(lines) if x.startswith('abc:')), agent); p.write_text('\\n'.join(lines)+'\\n')"

# 固定的上游镜像在启动 Selkies 前会等待 PulseAudio 并创建虚拟声卡。
RUN set -eu; \
    services=/etc/s6-overlay/s6-rc.d; \
    selkies="$services/svc-selkies/run"; \
    test "$(grep -cx '# Default sink setup' "$selkies")" = 1; \
    test "$(grep -cx '# Setup dev mode if defined' "$selkies")" = 1; \
    sed -i '/^# Default sink setup$/,/^# Setup dev mode if defined$/{ /^# Setup dev mode if defined$/!d; }' "$selkies"; \
    ! grep -Eq 'pactl|/defaults/pid' "$selkies"; \
    bash -n "$selkies"; \
    sed -i '/^# Clean out pulseaudio locks$/{N; /^# Clean out pulseaudio locks\nrm -f .*audio\.lock$/d; }' \
      "$services/init-selkies-config/run"; \
    rm "$services/user/contents.d/svc-pulseaudio" "$services/svc-selkies/dependencies.d/svc-pulseaudio"; \
    rm -r "$services/svc-pulseaudio"; \
    apt-get purge -y pulseaudio pulseaudio-utils

# 只读根文件系统所需的 Nginx、Selkies 和桌面运行目录仍放临时文件系统。
# 模板首行是说明，其余的注释是上游设置密码时启用的认证指令。
COPY terminal-nginx.conf /opt/herdr-terminal-nginx.conf
RUN cp -a /etc/nginx /opt/herdr-nginx-default && \
    tail -n +2 /opt/herdr-terminal-nginx.conf >> /defaults/default.conf && \
    cp -a /defaults /opt/herdr-defaults && \
    rm -rf /defaults && ln -s /run/herdr-defaults /defaults && \
    rm -rf /etc/nginx && ln -s /run/herdr-nginx /etc/nginx && \
    rm -rf /var/lib/nginx && ln -s /run/herdr-nginx-data /var/lib/nginx && \
    rm -rf /var/log/nginx && ln -s /run/herdr-nginx-log /var/log/nginx && \
    rm -rf /usr/share/selkies/web && ln -s /run/herdr-selkies-web /usr/share/selkies/web && \
    sed -i 's@/usr/share/selkies/web@/run/herdr-selkies-web@g' /etc/s6-overlay/s6-rc.d/init-nginx/run && \
    sed -i 's@/de-pid@/run/de-pid@g' /etc/s6-overlay/s6-rc.d/svc-de/run

# 固定分辨率须在 Selkies 读取浏览器设置之前写入。
COPY desktop-display.js /usr/share/selkies/selkies-dashboard/hf-display.js
RUN python3 -c 'from pathlib import Path; p=Path("/usr/share/selkies/selkies-dashboard/index.html"); s=p.read_text(); assert s.count("<head>")==1; p.write_text(s.replace("<head>", "<head><script src=\"hf-display.js\"></script>"))'

# Node、hc 和 Agent CLI 的版本完全复用 workspace 阶段，避免合并时漂移。
COPY --from=workspace /usr/local/bin/node /usr/local/bin/
COPY --from=workspace /usr/local/bin/herdr-core /usr/local/bin/herdr-core
COPY --from=workspace /usr/local/lib/node_modules /usr/local/lib/node_modules
COPY --from=terminal-build /build/out/ttyd /usr/local/bin/ttyd
COPY --from=terminal-build /build/LICENSE /usr/local/share/doc/ttyd/LICENSE
RUN ln -s herdr-core /usr/local/bin/hc && \
    ln -s ../lib/node_modules/npm/bin/npm-cli.js /usr/local/bin/npm && \
    ln -s ../lib/node_modules/npm/bin/npx-cli.js /usr/local/bin/npx && \
    ln -s ../lib/node_modules/@openai/codex/bin/codex.js /usr/local/bin/codex-cli && \
    ln -s ../lib/node_modules/@anthropic-ai/claude-code/bin/claude.exe /usr/local/bin/claude-cli

# SSH 只允许 agent 账户密钥登录，并由 s6 随图形服务持续运行。
COPY sshd_config /etc/ssh/sshd_config
COPY desktop-sshd-run /etc/s6-overlay/s6-rc.d/svc-herdr-sshd/run
COPY desktop-terminal-run /etc/s6-overlay/s6-rc.d/svc-herdr-terminal/run
COPY desktop-entry.sh /usr/local/bin/herdr-desktop-entry
COPY codex-browser /usr/local/bin/codex
COPY claude-browser /usr/local/bin/claude
COPY herdr-open-browser /usr/local/bin/herdr-open-browser
RUN chmod 0755 /usr/local/bin/herdr-desktop-entry /etc/s6-overlay/s6-rc.d/svc-herdr-sshd/run \
      /etc/s6-overlay/s6-rc.d/svc-herdr-terminal/run \
      /usr/local/bin/codex /usr/local/bin/claude /usr/local/bin/herdr-open-browser && \
    printf 'longrun\n' > /etc/s6-overlay/s6-rc.d/svc-herdr-sshd/type && \
    mkdir -p /etc/s6-overlay/s6-rc.d/svc-herdr-sshd/dependencies.d && \
    touch /etc/s6-overlay/s6-rc.d/svc-herdr-sshd/dependencies.d/init-adduser && \
    touch /etc/s6-overlay/s6-rc.d/user/contents.d/svc-herdr-sshd && \
    printf 'longrun\n' > /etc/s6-overlay/s6-rc.d/svc-herdr-terminal/type && \
    mkdir -p /etc/s6-overlay/s6-rc.d/svc-herdr-terminal/dependencies.d && \
    touch /etc/s6-overlay/s6-rc.d/svc-herdr-terminal/dependencies.d/init-adduser && \
    touch /etc/s6-overlay/s6-rc.d/user/contents.d/svc-herdr-terminal

# 固定运行环境，让浏览器和 Agent 使用同一持久家目录中的配置。
ENV PUID=1000 PGID=1000 LSIO_READ_ONLY_FS=1 DOTNET_ROOT=/agent-home/.dotnet
ENV SELKIES_AUDIO_ENABLED=false SELKIES_MICROPHONE_ENABLED=false SELKIES_UI_SIDEBAR_SHOW_AUDIO_SETTINGS=false
ENV PATH=/agent-home/.local/bin:/agent-home/.dotnet:/lsiopy/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
ENV BROWSER=/usr/local/bin/herdr-open-browser
# /tmp 只是 256M 内存盘；Agent 启动的程序按 TMPDIR、Claude Code 按 CLAUDE_CODE_TMPDIR 把临时文件写到持久盘，
# 入口脚本每次启动清空。SSH 会话不继承这里的 ENV，sshd_config 的 SetEnv 要写同样的值。
ENV TMPDIR=/agent-home/.cache/tmp CLAUDE_CODE_TMPDIR=/agent-home/.cache/claude-tmp
ENTRYPOINT ["/usr/local/bin/herdr-desktop-entry"]

# 容器内部健康检查覆盖 SSH 依赖、Selkies、Chromium 和网页入口。
HEALTHCHECK --interval=15s --timeout=6s --start-period=45s --retries=4 \
  CMD pgrep -x selkies >/dev/null && pgrep -x chromium >/dev/null && curl -fsS --max-time 5 -o /dev/null http://127.0.0.1:3000/
