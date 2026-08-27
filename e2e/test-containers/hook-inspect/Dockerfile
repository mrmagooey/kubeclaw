# KubeClaw Hook Inspect Test Container
# Dependency-free hook: only reacts when it sees hook-mutate's marker,
# proving the mutation propagated through the chain (dispatched second,
# after hook-mutate, via a higher `order`).

FROM node:20-alpine

WORKDIR /app

# Copy source (no dependencies to install — plain node:http)
COPY src ./src

# Expose default hook port
EXPOSE 8080

CMD ["node", "src/index.js"]
