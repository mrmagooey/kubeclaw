# KubeClaw Agent-Runner Container (Claude variant)
# Runs the agentic loop for execute_agent tool jobs and per-group direct
# agent runs (Tool Job tier). Channel pods run their own manifest image
# (src/k8s/channel-deploy.ts), not this one.

FROM node:22-slim

# Install system dependencies for Chromium
RUN apt-get update && apt-get install -y \
    chromium \
    fonts-liberation \
    fonts-noto-cjk \
    fonts-noto-color-emoji \
    libgbm1 \
    libnss3 \
    libatk-bridge2.0-0 \
    libgtk-3-0 \
    libx11-xcb1 \
    libxcomposite1 \
    libxdamage1 \
    libxrandr2 \
    libasound2 \
    libpangocairo-1.0-0 \
    libcups2 \
    libdrm2 \
    libxshmfence1 \
    curl \
    git \
    && rm -rf /var/lib/apt/lists/*

# Set Chromium path for agent-browser
ENV AGENT_BROWSER_EXECUTABLE_PATH=/usr/bin/chromium
ENV PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH=/usr/bin/chromium

# Install agent-browser globally
RUN npm install -g agent-browser

# Create app directory
WORKDIR /app

# Copy package files first for better caching
COPY container/agent-runner/package*.json ./

# Install dependencies
RUN npm install

# Copy source code
COPY container/agent-runner/ ./

# Build TypeScript
RUN npm run build

# Create workspace directories (agent-runner mode)
# /workspace/group — agent-runner group workspace
RUN mkdir -p /workspace/group /workspace/global /workspace/extra \
    /workspace/ipc/messages /workspace/ipc/tasks /workspace/ipc/input

# Create entrypoint script.
# Channel pods run from their own manifest image (src/k8s/channel-deploy.ts);
# this image only serves the agent-runner for execute_agent tool jobs and
# per-group agent runs. Reads ContainerInput JSON from stdin (Docker) or env
# vars (K8s).
RUN cat > /app/entrypoint.sh <<'ENTRYPOINT'
#!/bin/bash
set -e

if [ -n "$KUBECLAW_PROMPT" ]; then
  # Kubernetes mode: build ContainerInput JSON from env vars
  node -e "
process.stdout.write(JSON.stringify({
  prompt: process.env.KUBECLAW_PROMPT,
  groupFolder: process.env.KUBECLAW_GROUP_FOLDER || '',
  chatJid: process.env.KUBECLAW_CHAT_JID || '',
  sessionId: process.env.KUBECLAW_SESSION_ID || undefined,
  isMain: process.env.KUBECLAW_IS_MAIN === 'true',
  assistantName: process.env.KUBECLAW_ASSISTANT_NAME || 'Andy',
  isScheduledTask: process.env.KUBECLAW_IS_SCHEDULED === 'true',
}));
" > /tmp/input.json
else
  # Docker mode: read JSON from stdin
  cat > /tmp/input.json
fi
node /app/dist/index.js < /tmp/input.json
ENTRYPOINT
RUN chmod +x /app/entrypoint.sh

# Set ownership to node user (non-root) for writable directories
RUN chown -R node:node /workspace && chmod 777 /home/node

# Switch to non-root user (required for --dangerously-skip-permissions)
USER node

# Set working directory to group workspace
WORKDIR /workspace/group

# Entry point reads JSON from stdin, outputs JSON to stdout
ENTRYPOINT ["/app/entrypoint.sh"]
