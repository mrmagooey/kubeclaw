export const ENV_HTTPS_PROXY = 'HTTPS_PROXY';
export const ENV_HTTP_PROXY = 'HTTP_PROXY';
export const ENV_NO_PROXY = 'NO_PROXY';

export interface SidecarEnvOpts {
  port: number;
  brokerAddress: string;
}

// No NODE_EXTRA_CA_CERTS / SSL_CERT_FILE here: kubeclaw-infra's
// envoy-sidecar-config.yaml has no tls_certificate/private_key on the
// downstream listener, so Envoy never
// terminates or MITMs the workload's TLS. Built-in LLM/catalog destinations are
// rewritten to http:// base URLs (kubeclaw.llmBrokerEnv / baseUrlEnvs) so the
// workload speaks plaintext to the sidecar and Envoy originates real TLS
// upstream using the SYSTEM CA bundle. Direct https:// calls the workload makes
// on its own are NOT tunneled through the sidecar (kubeclaw-infra's
// envoy-sidecar-config.yaml has no upgrade_configs/CONNECT support — its
// only route is prefix: "/"); a
// proxy-honoring client would be rejected. Clients that ignore HTTPS_PROXY for
// https:// (Node's fetch/undici) go direct and validate against their own
// system trust store — which SSL_CERT_FILE pointing at only the private CA
// would have broken, since it replaces rather than augments that store.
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
      value: `localhost,127.0.0.1,kubeclaw-redis,${opts.brokerAddress},ollama,.svc,.svc.cluster.local,.cluster.local`,
    },
  ];
}
