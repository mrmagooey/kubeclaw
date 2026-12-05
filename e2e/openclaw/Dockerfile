# OpenClaw, its kubeclaw-runs plugin and the model shim, for the confined-pod test (README.md, "Confined pod").
# Built by build-image.sh; nothing here is a KubeClaw product image.
FROM node:26-slim
WORKDIR /opt/openclaw
COPY package.json package-lock.json ./
RUN npm ci --no-audit --no-fund && npm cache clean --force
COPY plugin ./plugin
COPY model-shim.mjs ./
# The image's unprivileged user (uid 1000). The pod also sets runAsNonRoot and a read-only root filesystem.
USER node
