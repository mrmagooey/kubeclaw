# Build context is the REPO ROOT (see conformance/run-channel-conformance.sh),
# not this directory — index.ts imports core's real src/ipc/validate.ts and
# generated proto types by relative path, so those must be in the build
# context too. Only the two runtime deps that file needs are installed
# directly; core's full package.json is not used here (its other production
# dependencies, e.g. better-sqlite3's native build, add nothing this fixture
# needs and would slow the image down for no benefit).
FROM node:22-alpine
WORKDIR /app
RUN npm install --no-save ioredis@5 @bufbuild/protobuf@2 tsx@4
COPY src/ipc/validate.ts ./src/ipc/validate.ts
COPY src/gen/kubeclaw/channel/v1 ./src/gen/kubeclaw/channel/v1
COPY conformance/fake-orchestrator/index.ts ./conformance/fake-orchestrator/index.ts
CMD ["npx", "tsx", "conformance/fake-orchestrator/index.ts"]
