export const ENV_HTTPS_PROXY = 'HTTPS_PROXY';
export const ENV_HTTP_PROXY = 'HTTP_PROXY';
export const ENV_NO_PROXY = 'NO_PROXY';

export interface SidecarEnvOpts {
  port: number;
}

// No NODE_EXTRA_CA_CERTS / SSL_CERT_FILE here: envoy-sidecar-config.yaml has no
// tls_certificate/private_key on the downstream listener, so Envoy never
// terminates or MITMs the workload's TLS. Built-in LLM/catalog destinations are
// rewritten to http:// base URLs (kubeclaw.llmBrokerEnv / baseUrlEnvs) so the
// workload speaks plaintext to the sidecar and Envoy originates real TLS
// upstream using the SYSTEM CA bundle. Any other direct HTTPS call the workload
// makes is end-to-end TLS to the real destination, validated by the system
// trust store — which SSL_CERT_FILE pointing at only the private CA would have
// broken, since it replaces rather than augments the default trust store.
export function workloadEnvForSidecar(
  opts: SidecarEnvOpts,
): Array<{ name: string; value: string }> {
  const proxy = `http://127.0.0.1:${opts.port}`;
  return [
    { name: ENV_HTTPS_PROXY, value: proxy },
    { name: ENV_HTTP_PROXY, value: proxy },
    {
      // keep in sync with helm/kubeclaw/templates/_helpers.tpl kubeclaw.credentialSidecarEnv
      name: ENV_NO_PROXY,
      value:
        'localhost,127.0.0.1,kubeclaw-redis,kubeclaw-credential-broker,ollama,.svc,.svc.cluster.local,.cluster.local',
    },
  ];
}
