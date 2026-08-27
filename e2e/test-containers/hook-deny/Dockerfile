# KubeClaw Hook Deny Test Container
# Dependency-free tool.pre hook: denies the search_web tool, allows everything else.

FROM node:20-alpine

WORKDIR /app

# Copy source (no dependencies to install — plain node:http)
COPY src ./src

# Expose default hook port
EXPOSE 8080

CMD ["node", "src/index.js"]
