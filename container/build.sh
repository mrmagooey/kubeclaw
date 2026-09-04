#!/bin/bash
# Build KubeClaw container images (four-tier architecture)
# All LLM providers share the single canonical kubeclaw-agent:latest image.

set -e

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$SCRIPT_DIR/.."

CONTAINER_RUNTIME="${CONTAINER_RUNTIME:-docker}"

# Parse command line arguments
BUILD_AGENT=true
BUILD_BROWSER=false
BUILD_ORCHESTRATOR=false
BUILD_WORKFLOW_ENGINE=false
BUILD_E2E_FIXTURES=false
while [[ $# -gt 0 ]]; do
  case $1 in
    --browser)
      BUILD_BROWSER=true
      shift
      ;;
    --e2e-fixtures)
      BUILD_E2E_FIXTURES=true
      shift
      ;;
    --workflow-engine)
      BUILD_WORKFLOW_ENGINE=true
      shift
      ;;
    --orchestrator)
      BUILD_ORCHESTRATOR=true
      shift
      ;;
    --all)
      # The canonical first-party production image set. The browser sidecar is
      # NOT included — it is legacy (see below); the modern `browser` catalog
      # tool uses a third-party chromium image via the CDP bridge. Build the
      # legacy sidecar explicitly with --browser if you still use it.
      BUILD_AGENT=true
      BUILD_ORCHESTRATOR=true
      BUILD_WORKFLOW_ENGINE=true
      shift
      ;;
    *)
      echo "Unknown option: $1"
      echo "Usage: $0 [--browser|--orchestrator|--workflow-engine|--e2e-fixtures|--all]"
      exit 1
      ;;
  esac
done

echo "Building KubeClaw container images..."
echo "Container runtime: ${CONTAINER_RUNTIME}"
echo ""

# Build agent image (multi-provider: claude, openrouter, openai, ollama, ...)
if [ "$BUILD_AGENT" = true ]; then
  echo "Building agent image..."
  echo "Image: kubeclaw-agent:latest"
  ${CONTAINER_RUNTIME} build --network=host -f container/Dockerfile -t kubeclaw-agent:latest .
  echo "Agent build complete!"
  echo ""
fi

# Build Browser Sidecar (LEGACY)
# Only used by the deprecated agent-job `browserSidecar` flag. The current
# `browser` catalog tool uses a third-party chromium image (chromedp/
# headless-shell) driven by the in-agent CDP bridge — no first-party image.
# Kept opt-in (--browser) for back-compat; not part of --all.
if [ "$BUILD_BROWSER" = true ]; then
  echo "Building Browser Sidecar (legacy)..."
  echo "Image: kubeclaw-browser-sidecar:latest"
  if [ -d "container/browser" ]; then
    ${CONTAINER_RUNTIME} build --network=host -f container/browser/Dockerfile -t kubeclaw-browser-sidecar:latest container/browser
    echo "Browser sidecar build complete!"
  else
    echo "WARNING: browser directory not found, skipping browser sidecar build"
  fi
  echo ""
fi

# Build Workflow Engine
if [ "$BUILD_WORKFLOW_ENGINE" = true ]; then
  echo "Building Workflow Engine..."
  echo "Image: kubeclaw-workflow-engine:latest"
  if [ -d "container/workflow-engine" ]; then
    ${CONTAINER_RUNTIME} build --network=host -f container/workflow-engine/Dockerfile -t kubeclaw-workflow-engine:latest container/workflow-engine
    echo "Workflow Engine build complete!"
  else
    echo "WARNING: container/workflow-engine directory not found, skipping workflow engine build"
  fi
  echo ""
fi

# Build Orchestrator
if [ "$BUILD_ORCHESTRATOR" = true ]; then
  echo "Building Orchestrator..."
  echo "Image: kubeclaw-orchestrator:latest"
  ${CONTAINER_RUNTIME} build --network=host -f Dockerfile -t kubeclaw-orchestrator:latest .
  echo "Orchestrator build complete!"
  echo ""
fi

# Build the e2e channel-image fixture (TEST FIXTURE ONLY — see
# e2e/fixtures/channel-image/Dockerfile; sub-plan C replaces this with
# kubeclaw-channel-echo). Requires kubeclaw-orchestrator:latest to already
# exist as its base image — build with --orchestrator (or --all) first, or
# on a host where it's already built.
if [ "$BUILD_E2E_FIXTURES" = true ]; then
  echo "Building e2e channel-image fixture..."
  echo "Image: kubeclaw-channel-http-fixture:latest"
  bash e2e/fixtures/channel-image/build.sh
  echo "e2e fixture build complete!"
  echo ""
fi

echo "================================"
echo "Build complete!"

if [ "$BUILD_AGENT" = true ]; then
  echo "  Agent image: kubeclaw-agent:latest"
fi
if [ "$BUILD_BROWSER" = true ] && [ -d "container/browser" ]; then
  echo "  Browser sidecar image (legacy): kubeclaw-browser-sidecar:latest"
fi
if [ "$BUILD_ORCHESTRATOR" = true ]; then
  echo "  Orchestrator image: kubeclaw-orchestrator:latest"
fi
if [ "$BUILD_WORKFLOW_ENGINE" = true ] && [ -d "container/workflow-engine" ]; then
  echo "  Workflow Engine image: kubeclaw-workflow-engine:latest"
fi
if [ "$BUILD_E2E_FIXTURES" = true ]; then
  echo "  e2e channel-image fixture (test only): kubeclaw-channel-http-fixture:latest"
fi
echo ""
echo "Test agent with:"
echo "  echo '{\"prompt\":\"What is 2+2?\",\"groupFolder\":\"test\",\"chatJid\":\"test@g.us\",\"isMain\":false}' | ${CONTAINER_RUNTIME} run -i kubeclaw-agent:latest"
