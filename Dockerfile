# KubeClaw Orchestrator Container
# Top-level pod in the four-tier architecture (Orchestrator / Channel /
# Capability / Tool Job). Manages channel pods, routes messages, and
# coordinates capability and tool-job lifecycles via the K8s API.

FROM node:20-slim

# Install system dependencies
RUN apt-get update && apt-get install -y \
    curl \
    git \
    python3 \
    && rm -rf /var/lib/apt/lists/*

# Create app directory
WORKDIR /app

# Copy package files first for better caching
COPY package*.json ./

# Install dependencies (sql.js is pure JS, no native build needed)
RUN npm install

# Copy source code
COPY . .

# Build TypeScript
RUN npm run build

# Bundle the two critical-path entrypoints into single files.
# Node spends ~25s parsing this project's ~7000-file module graph at every pod
# start (CPU-bound; a warm page cache does not help). Measured in-pod:
# 31.6s unbundled vs 6.5s bundled. The channel and orchestrator both gate
# `helm install` readiness. See scripts/bundle-entrypoints.mjs.
RUN npm run build:bundle

# Create runtime directories (groups and store are overridden by PVCs in K8s;
# these exist so the orchestrator works when run locally without volume mounts)
RUN mkdir -p /app/groups /app/store && \
    chown -R 1000:1000 /app/groups /app/store

# Set environment variables
ENV KUBECLAW_RUNTIME=kubernetes
ENV REDIS_URL=redis://kubeclaw-redis:6379
ENV KUBECLAW_NAMESPACE=kubeclaw

# Expose port (if needed for health checks)
EXPOSE 8080

# Run the orchestrator
CMD ["node", "dist/index.js"]
