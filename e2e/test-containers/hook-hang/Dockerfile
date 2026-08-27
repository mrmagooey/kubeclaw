# KubeClaw Hook Hang Test Container
# Dependency-free hook: answers /health but never responds to /hook, so the
# caller's per-hook timeout (src/hooks/client.ts's AbortSignal) always fires.
# Exercises the individual-hook failure path (fails CLOSED via failurePolicy)
# as distinct from hook-ENUMERATION failure (fails open) — see docs/HOOKS.md.

FROM node:20-alpine

WORKDIR /app

# Copy source (no dependencies to install — plain node:http)
COPY src ./src

# Expose default hook port
EXPOSE 8080

CMD ["node", "src/index.js"]
