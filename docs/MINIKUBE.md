# KubeClaw on minikube (Laptop Deployment)

Run KubeClaw locally on a laptop using minikube and **Falco** for runtime security. A single command provisions the cluster, builds images, installs security tooling, and deploys KubeClaw.

By default the setup uses minikube's built-in **bridge** CNI (or auto-detects the best CNI for your host). Cilium is opt-in via `--cni=cilium` or `--with-cilium`. Falco is installed by default and can be skipped with `--skip-falco`.

## Before You Start

> **Read this even if you're in a hurry** — several host-level issues regularly bite users during laptop setup:
> - **Linux hosts (especially Ubuntu 22.04+)**: `fs.inotify.max_user_instances` must be ≥ 512. The default (128 on Ubuntu) is too low. See the main [INSTALL.md](../INSTALL.md) → Troubleshooting → "Linux inotify limits".
> - **iptables-nft on Ubuntu 24.04+**: Cilium does not work with the default `iptables-nft`. The setup auto-detects this and falls back to bridge CNI.
> - **Resources**: Budget ~6 GB RAM and 4 CPUs free for the minikube VM. The setup script defaults to `--memory 6144` and `--cpus 4` — adjust if you have less headroom (see the setup options).
> - **Build time**: First-time setup takes ~10 minutes total. Most of that is Falco's eBPF probe compilation (3 minutes) and Docker image builds (2–3 minutes). Rerunning `npm run setup:minikube` is much faster if the cluster already exists.
> - **Network security**: With Cilium CNI active, tool jobs can only reach `api.anthropic.com` and `statsig.anthropic.com` by default. See "Network security (CiliumNetworkPolicy) and the credential broker" to allow additional FQDNs or unlock tool-friendly mode for browser automation and unrestricted HTTPS.

## Prerequisites

Install the following before running setup:

| Tool | Install |
|---|---|
| [minikube](https://minikube.sigs.k8s.io/docs/start/) | `brew install minikube` / package manager |
| [kubectl](https://kubernetes.io/docs/tasks/tools/) | usually bundled with minikube |
| [helm](https://helm.sh/docs/intro/install/) | `brew install helm` |
| [docker](https://docs.docker.com/get-docker/) | Docker Desktop or Docker Engine |

**Minimum resources:** 4 CPUs and 6 GB RAM free for the minikube VM (plus host OS overhead).

## Quick Start

```bash
npm run setup:minikube
```

After ~10 minutes (mostly Falco's eBPF probe compilation) you'll have:

- A minikube cluster (bridge CNI by default, or Cilium if requested via `--cni=cilium`)
- Falco monitoring tool job behaviour (unless skipped with `--skip-falco`)
- KubeClaw orchestrator and Redis deployed and ready

With `--with-infra <path-to-kubeclaw-infra-chart>`, you also get cert-manager (managing the internal CA) and the `kubeclaw-infra` release (credential broker + network substrate) installed first — see [Installing kubeclaw-infra](#installing-kubeclaw-infra) below.

Then run `/setup` in Claude Code to configure your API keys and channels.

### Flags

| Flag | Default | Description |
|---|---|---|
| `--reset` | off | Delete and recreate the minikube cluster from scratch |
| `--skip-build` | off | Skip container image build (use existing images in the minikube daemon) |
| `--skip-falco` | off | Skip Falco installation (Cilium network policy enforcement still active) |
| `--skip-cert-manager` | off | Skip cert-manager installation (only relevant with `--with-infra`; pass when cert-manager is managed elsewhere or when running with `credentialInjection.mode=off`). |
| `--cpus N` | `4` | Number of CPUs to allocate to the minikube VM |
| `--memory N` | `6144` | RAM to allocate in MiB (e.g. `--memory 8192` for 8 GB) |
| `--disk SIZE` | `20g` | Disk size for the minikube VM (e.g. `--disk 40g`) |
| `--profile <name>` | minikube default | Name the minikube profile/cluster. Useful for running multiple kubeclaw clusters on one machine. |
| `--cni <auto\|bridge\|cilium>` | `auto` | Choose the CNI. `auto` detects the host iptables backend and falls back to `bridge` on iptables-nft hosts. `cilium` enables FQDN egress policies but requires an iptables-legacy compatible host. |
| `--with-cilium` | off | Shortcut for `--cni=cilium`. |
| `--with-infra <path>` | off | Install the `kubeclaw-infra` chart (credential broker + network substrate) from the given chart checkout before this repo's own chart. Also enables the cert-manager phase. |

Examples:

```bash
npm run setup:minikube -- --reset             # delete and recreate the minikube cluster
npm run setup:minikube -- --skip-build        # skip container image build (use existing)
npm run setup:minikube -- --skip-falco        # skip Falco install (faster, less security monitoring)
npm run setup:minikube -- --skip-falco --skip-build  # fastest re-deploy
npm run setup:minikube -- --with-infra ../kubeclaw-infra/helm/kubeclaw-infra  # install kubeclaw-infra (credential broker) first
npm run setup:minikube -- --with-infra ../kubeclaw-infra/helm/kubeclaw-infra --skip-cert-manager  # ...but cert-manager is managed elsewhere
npm run setup:minikube -- --cpus 6            # use 6 CPUs (default: 4)
npm run setup:minikube -- --memory 8192       # use 8 GB RAM (default: 6144 MiB)
npm run setup:minikube -- --profile kubeclaw  # use a named minikube profile (default: minikube)
npm run setup:minikube -- --with-cilium       # opt-in to Cilium CNI
npm run setup:minikube -- --cni=cilium        # same as --with-cilium
npm run setup:minikube -- --cni=bridge        # force bridge CNI (minikube default)
npm run setup:minikube -- --cni=auto          # auto-detect based on host iptables backend (default)
```

`--profile` lets you run KubeClaw alongside other minikube clusters without collision. The profile name is passed as `-p <name>` to every `minikube` command. `minikube start -p <name>` automatically sets the matching kubectl context, so all subsequent `kubectl` calls follow the correct cluster.

## What It Does

The script runs six phases in order, plus two conditional ones (`--with-infra`):

### Phase 1 — Start minikube

Starts minikube with the Docker driver and the resolved CNI. The default CNI mode is `auto`:

- **auto (default):** Detects the host iptables backend by running `iptables --version`. If the output contains `nf_tables` (Ubuntu 24.04 default), the setup falls back to `bridge` and logs a warning. Otherwise it uses Cilium.
- **bridge:** Uses minikube's built-in bridge CNI. Works on all hosts. No FQDN egress policies.
- **cilium:** Uses Cilium CNI. Requires iptables-legacy-compatible hosts. Enables FQDN egress policies.

If minikube is already running with Cilium and `--cni=cilium` is active, this phase is skipped. If it's running without Cilium and Cilium was requested, re-run with `--reset`.

## CNI Selection

The CNI controls network policy enforcement and eBPF-based packet filtering.

| CNI | FQDN egress policies | Requires | Notes |
|---|---|---|---|
| bridge | No | nothing | Works everywhere; standard K8s NetworkPolicy only |
| cilium | Yes | iptables-legacy | Blocks non-allowlisted FQDNs; better observability |

**Default:** `auto` — bridge is selected automatically on hosts using iptables-nft (Ubuntu 24.04+). Cilium is selected on hosts with iptables-legacy.

**When to choose Cilium:** You want strict FQDN egress policies (blocking agent internet access to non-allowlisted hostnames). Your host uses iptables-legacy (`iptables --version` shows `legacy`, not `nf_tables`).

**When to stick with bridge:** You're on Ubuntu 24.04 or any host where `iptables --version` reports `nf_tables`. Cilium will crashloop on these hosts due to kernel iptables incompatibility.

### Phase 2 — Build images

Sets `DOCKER_HOST` to minikube's internal Docker daemon and builds the container images directly inside it. No image registry or `minikube image load` needed — `imagePullPolicy: Never` picks them up instantly.

Skipped with `--skip-build`.

### Phase 3 — Install Falco (opt-in, on by default)

Installs Falco from the [falcosecurity Helm chart](https://github.com/falcosecurity/charts) using the `modern_ebpf` driver — CO-RE eBPF that works without kernel headers or `/sys/kernel/debug` access, compatible with minikube's Docker-based node.

Four custom rules are deployed for KubeClaw agent pods:

| Rule | Priority | What it catches |
|---|---|---|
| Unexpected outbound port | WARNING | Connections to ports other than 53, 443, 6379 |
| Privilege escalation attempt | CRITICAL | su, sudo, newgrp, newuidmap, newgidmap |
| Sensitive file read | ERROR | SSH keys, AWS credentials, /etc/shadow, .kube/config |
| Unexpected shell spawn | WARNING | Shells launched from non-entrypoint parents |

View alerts: `kubectl logs -n falco daemonset/falco --follow`

**Skip with `--skip-falco`** — Cilium network policy enforcement remains active. Use this for faster re-deploys or when you don't need runtime syscall monitoring.

### Phase 3.5 — Install cert-manager (idempotent, `--with-infra` only) {#installing-kubeclaw-infra}

This repo's own chart has no `cert-manager.io` resources — the credential broker's internal-CA `Issuer`/`Certificate` templates moved to the `kubeclaw-infra` chart. This phase therefore only runs when `--with-infra` is passed, since that's the only case where a chart needing cert-manager is about to be installed.

When it runs: installs cert-manager v1.16.x from the [jetstack Helm chart](https://artifacthub.io/packages/helm/cert-manager/cert-manager) into the `cert-manager` namespace, then waits up to 60 seconds for the admission webhook to become Ready. Idempotent — if a cert-manager release is already present, this is a no-op. Pass `--skip-cert-manager` to bypass entirely when you have cert-manager managed elsewhere, or when running with `credentialInjection.mode=off` (env-var injection of API keys, no broker/sidecar required).

### Phase 3.75 — Install kubeclaw-infra (`--with-infra` only)

Runs `helm upgrade --install kubeclaw-infra <path>` against the chart checkout passed to `--with-infra`, into the same `kubeclaw` namespace this repo's own chart uses, before that chart is installed. Ordering matters: `kubeclaw-infra` owns the credential broker Deployment/Service that this repo's credential-injection sidecar talks to (see `credentialInjection.mode` in `helm/kubeclaw/values.yaml`), so it must exist before core's channel pods come up pointing at it. Applies `values-minikube.yaml` from the infra chart checkout automatically if present.

Skipped by default so this script still works standalone against a kubeclaw-core-only checkout — most day-to-day development doesn't need the broker (`credentialInjection.mode=off` works without it).

### Phase 4 — Deploy KubeClaw via Helm

Deploys KubeClaw using the Helm chart with `helm/kubeclaw/values-minikube.yaml` (laptop-sized resource requests). When Cilium is in use, `values-cilium.yaml` is also applied — it sets this chart's own `ciliumNetworkPolicy.enabled` toggle and `credentialInjection.mode`; the FQDN allowlists themselves now render from the `kubeclaw-infra` chart. Immediately after the Helm install, the script applies `pod-security.kubernetes.io/enforce=privileged` labels to the `kubeclaw` namespace so the admission controller permits privileged pods (Redis, orchestrator).

### Phase 5 — Verify

Checks that the orchestrator, Redis, Falco (if installed), and CiliumNetworkPolicy resources are all present and ready.

## Network security (CiliumNetworkPolicy) and the credential broker

Both now live in a separate repo and chart, `kubeclaw-infra` — see its
`docs/MINIKUBE.md` for the FQDN allowlists (`ciliumNetworkPolicy.{agent,
orchestrator,channel,toolPod}.allowedFQDNs`), tool-friendly mode, and
per-channel FQDN additions. Install it first:

    npm run setup:minikube -- --with-infra ../kubeclaw-infra/helm/kubeclaw-infra

This installs `kubeclaw-infra` into the same `kubeclaw` namespace, before
this repo's own chart. `credentialInjection.mode` and `.auditOnly` MUST be
set to the same values in both charts — see kubeclaw-infra's
`helm/kubeclaw-infra/values.yaml` header comment.

This repo's own `ciliumNetworkPolicy.enabled` toggle still exists (it feeds
`CREDENTIAL_INJECTION_MODE`-adjacent runtime checks in `src/k8s/egress/*`)
but no longer takes an FQDN allowlist — that schema is infra-only now.

## Resource Usage

Approximate peak on a 6 GB minikube node:

| Component | Memory limit |
|---|---|
| Orchestrator | 256 Mi |
| Redis | 512 Mi |
| Falco | 512 Mi |
| One tool job | 2 Gi |
| **Total peak** | **~3.3 Gi** |

This leaves headroom on a 6 GB node. Increase `--memory` if you run multiple concurrent tool jobs (max 3 by default).

## Troubleshooting

```bash
# Overall pod status
kubectl get pods -n kubeclaw
kubectl get pods -n falco
kubectl get pods -n kube-system -l k8s-app=cilium

# Orchestrator logs
kubectl logs -n kubeclaw deploy/kubeclaw-orchestrator --tail=50

# Falco alerts
kubectl logs -n falco daemonset/falco --tail=50

# Check CiliumNetworkPolicy is applied
kubectl get ciliumnetworkpolicies -n kubeclaw

# Test that agent egress is restricted (should be blocked):
kubectl run test --rm -it --image=alpine --labels='app=kubeclaw-agent' \
  -- wget -qO- --timeout=5 https://example.com

# Verify Cilium is enforcing policies
kubectl exec -n kube-system daemonset/cilium -- cilium policy get
```

### Common Issues

**Cilium fails to start on Ubuntu 24.04 / iptables-nft hosts:** Symptoms include `cilium-operator` crashlooping, `kube-proxy` errors (`failed complete: too many open files`), and cilium init containers failing with `dial tcp 10.96.0.1:443: connect: no route to host`. This happens because Cilium requires iptables-legacy but Ubuntu 24.04 defaults to `iptables-nft`. Workaround: use bridge CNI instead.

```bash
# Reset and use bridge CNI
npm run setup:minikube -- --reset --cni=bridge

# Or verify what your host uses:
iptables --version   # shows "(nf_tables)" or "(legacy)"
```

**`cilium_not_ready` after start:** Cilium's eBPF programs take 60–90 seconds to load. Wait a moment and retry. If it persists: `kubectl describe daemonset cilium -n kube-system`.

**`falco_not_ready`:** The `modern_ebpf` probe needs to compile on first boot. Wait up to 3 minutes. Check: `kubectl logs -n falco daemonset/falco`.

**Images not found (`ErrImageNeverPull`):** The build phase failed or was skipped. Run `npm run setup:minikube -- --skip-falco` to rebuild without reinstalling Falco, or check Docker build logs.

**Tool jobs blocked:** If a tool job can't reach the API, check the CiliumNetworkPolicy allowlist in `kubeclaw-infra`'s `values-cilium.yaml` (see its `docs/MINIKUBE.md`) and redeploy that chart with `helm upgrade`.

## Stopping and Cleanup

```bash
minikube stop          # suspend the cluster (preserves state)
minikube start         # resume

minikube delete        # permanently destroy the cluster and all data
```

To upgrade KubeClaw after pulling changes:

```bash
npm run build
npm run setup:minikube -- --skip-falco  # skips Falco reinstall (already installed)
```
