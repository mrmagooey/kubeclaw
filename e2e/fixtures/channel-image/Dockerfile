# TEST FIXTURE ONLY. Core e2e needs a channel image before kubeclaw-channel-echo
# exists (sub-plan C). Production channels build from their own base; see spec §3.
#
# This wraps the same http channel-entry.js adapter the deleted npm bootstrap
# path used to install at runtime (helm/kubeclaw/files/channel-src/http,
# removed in Task 9) — now baked into an OCI image FROM kubeclaw-orchestrator,
# which already has the Node runtime and src/channel-sdk/ the adapter needs.
ARG BASE=kubeclaw-orchestrator:latest
FROM ${BASE}
WORKDIR /runtime
COPY package.json ./
RUN npm install --omit=dev --ignore-scripts
COPY channel-entry.js ./
WORKDIR /app
CMD ["node", "dist/channel-runner.js"]
