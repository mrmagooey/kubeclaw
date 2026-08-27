# KubeClaw Hook Mutate Test Container
# Dependency-free hook: mutates search_web's arguments at tool.pre, and
# mutates every result at tool.post. Pairs with hook-inspect, which checks
# whether the mutation it emits actually reached the next hook in the chain.

FROM node:20-alpine

WORKDIR /app

# Copy source (no dependencies to install — plain node:http)
COPY src ./src

# Expose default hook port
EXPOSE 8080

CMD ["node", "src/index.js"]
