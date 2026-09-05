/**
 * Pod-spec helpers for the credential-injection sidecar.
 *
 * The string constants below are CROSS-COMPONENT CONTRACTS — changing them
 * here without updating the corresponding Helm templates (now in the
 * kubeclaw-infra repo) will silently break the sidecar at runtime (mount
 * fails / token rejected / cert not trusted):
 *
 *   - `kubeclaw-envoy-sidecar`  → must match the ConfigMap rendered by
 *     kubeclaw-infra's envoy-sidecar-config.yaml
 *   - `kubeclaw-credential-broker` → must match BROKER_AUDIENCE in
 *     kubeclaw-infra's credential-broker.yaml
 *
 * (This file no longer references `kubeclaw-egress-ca-tls` — nothing here
 * mounts the private CA; see workloadEnvForSidecar() in workload-env.ts for why.)
 */

import type {
  V1Container,
  V1Volume,
  V1VolumeMount,
} from '@kubernetes/client-node';

export interface SidecarOpts {
  image: string;
  port: number;
}

export function sidecarContainerSpec(opts: SidecarOpts): V1Container {
  return {
    name: 'credential-sidecar',
    image: opts.image,
    args: ['-c', '/etc/envoy/envoy.yaml'],
    ports: [{ name: 'proxy', containerPort: opts.port }],
    volumeMounts: sidecarVolumeMounts(),
    resources: {
      requests: { cpu: '25m', memory: '32Mi' },
      limits: { cpu: '200m', memory: '128Mi' },
    },
    securityContext: {
      runAsNonRoot: true,
      runAsUser: 1337,
      allowPrivilegeEscalation: false,
      readOnlyRootFilesystem: true,
      capabilities: { drop: ['ALL'] },
    },
  };
}

export function sidecarVolumes(): V1Volume[] {
  return [
    {
      name: 'envoy-config',
      configMap: { name: 'kubeclaw-envoy-sidecar' },
    },
    {
      name: 'broker-token',
      projected: {
        sources: [
          {
            serviceAccountToken: {
              audience: 'kubeclaw-credential-broker',
              expirationSeconds: 600,
              path: 'broker-token',
            },
          },
        ],
      },
    },
    // No egress-ca volume: neither Envoy (no tls_certificate in
    // kubeclaw-infra's envoy-sidecar-config.yaml) nor the workload (built-in/catalog
    // destinations are rewritten to http:// base URLs; see workload-env.ts)
    // ever reads the private CA. See sidecarVolumeMounts() below.
  ];
}

export function sidecarVolumeMounts(): V1VolumeMount[] {
  return [
    { name: 'envoy-config', mountPath: '/etc/envoy', readOnly: true },
    {
      name: 'broker-token',
      mountPath: '/var/run/secrets/tokens',
      readOnly: true,
    },
    // The egress CA is deliberately NOT mounted here (nor anywhere else). Mounting
    // a Secret volume at /etc/ssl/certs replaces the directory, deleting
    // ca-certificates.crt — which is exactly the file kubeclaw-infra's
    // envoy-sidecar-config.yaml's validation_context.trusted_ca reads. Envoy never references the private CA
    // (no tls_certificate on the downstream listener — it doesn't MITM TLS), and
    // the workload doesn't need it either: see workload-env.ts.
  ];
}
