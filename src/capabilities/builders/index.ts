import { KUBECLAW_NAMESPACE } from '../../config.js';
import type {
  CapabilitySpec,
  RagCapabilitySpec,
  TranscriptionCapabilitySpec,
} from '../types.js';
import { buildMcpYaml } from './mcp.js';
import { buildHttpYaml } from './http.js';
import { buildWorkflowYaml } from './workflow.js';
import { buildHookYaml } from './hook.js';
import { renderDeploymentAndService, deploymentName } from './common.js';

const RAG_DEFAULT_PORT = 6333;
const RAG_DEFAULT_STORAGE = { sizeGi: 20, mountPath: '/qdrant/storage' };
const RAG_DEFAULT_HEALTH_PATH = '/healthz';

const TRANSCRIPTION_DEFAULT_PORT = 9000;
const TRANSCRIPTION_DEFAULT_HEALTH_PATH = '/health';

function buildRagYaml(spec: RagCapabilitySpec): string {
  const storage = spec.storage ?? RAG_DEFAULT_STORAGE;
  return renderDeploymentAndService({
    name: deploymentName(spec.name),
    namespace: KUBECLAW_NAMESPACE,
    component: 'capability-rag',
    image: spec.image,
    port: spec.port ?? RAG_DEFAULT_PORT,
    env: {
      // Qdrant's default snapshots_path is ./snapshots, i.e. /qdrant/snapshots
      // — OUTSIDE the mounted PVC. The published image is built with USER_ID=0,
      // so that directory is not pre-created and /qdrant is root-owned, while
      // renderContainerSecurity defaults the container to runAsUser 1000.
      // Qdrant therefore panics on startup with PermissionDenied creating
      // ./snapshots/tmp and the pod never becomes Ready. Point it at the PVC
      // mount, which is already writable. Verified against qdrant:latest:
      // non-root without this env panics; with it, HTTP listens on 6333.
      QDRANT__STORAGE__SNAPSHOTS_PATH: `${storage.mountPath}/snapshots`,
      ...spec.env,
    },
    envFromSecrets: spec.envFromSecrets,
    command: spec.command,
    args: spec.args,
    resources: spec.resources,
    healthPath: spec.healthPath ?? RAG_DEFAULT_HEALTH_PATH,
    storage,
    probe: spec.probe,
    scheduling: spec.scheduling,
    podSecurity: spec.podSecurity,
    capabilityName: spec.name,
  });
}

function buildTranscriptionYaml(spec: TranscriptionCapabilitySpec): string {
  return renderDeploymentAndService({
    name: deploymentName(spec.name),
    namespace: KUBECLAW_NAMESPACE,
    component: 'capability-transcription',
    image: spec.image,
    port: spec.port ?? TRANSCRIPTION_DEFAULT_PORT,
    env: {
      // Whisper-class STT images download their model to ~/.cache/whisper on
      // first start. renderContainerSecurity defaults the container to
      // runAsUser 1000, and with HOME unset "~" resolves to "/", so the
      // download dies with PermissionError on '/.cache' and the pod never
      // reaches Ready. Point HOME at a writable path -- the PVC mount when one
      // is configured (so the model survives restarts), otherwise /tmp.
      // Verified against onerahmet/openai-whisper-asr-webservice: as UID 1000
      // it fails on '/.cache'; with HOME set it serves HTTP 200 in ~90 s on a
      // CPU-only node.
      HOME: spec.storage?.mountPath ?? '/tmp',
      ...spec.env,
    },
    envFromSecrets: spec.envFromSecrets,
    command: spec.command,
    args: spec.args,
    resources: spec.resources,
    healthPath: spec.healthPath ?? TRANSCRIPTION_DEFAULT_HEALTH_PATH,
    storage: spec.storage,
    probe: spec.probe,
    scheduling: spec.scheduling,
    podSecurity: spec.podSecurity,
    capabilityName: spec.name,
  });
}

export function buildYaml(spec: CapabilitySpec): string {
  switch (spec.kind) {
    case 'mcp':
      return buildMcpYaml(spec);
    case 'http':
      return buildHttpYaml(spec);
    case 'rag':
      return buildRagYaml(spec);
    case 'transcription':
      return buildTranscriptionYaml(spec);
    case 'workflow':
      return buildWorkflowYaml(spec);
    case 'hook':
      return buildHookYaml(spec);
    default: {
      const _exhaustive: never = spec;
      void _exhaustive;
      throw new Error('Unknown capability kind');
    }
  }
}
