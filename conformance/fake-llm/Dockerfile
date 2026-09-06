# Build context is the repo root (see conformance/run-channel-conformance.sh)
# for consistency with fake-orchestrator's Dockerfile, though this one only
# needs its own index.ts (no core imports).
FROM node:22-alpine
WORKDIR /app
RUN npm install --no-save tsx@4
COPY conformance/fake-llm/index.ts ./conformance/fake-llm/index.ts
CMD ["npx", "tsx", "conformance/fake-llm/index.ts"]
