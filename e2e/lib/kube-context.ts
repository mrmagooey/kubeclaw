/**
 * The kubectl context every e2e test talks to.
 *
 * **This suite targets minikube only.** 31 test files used to hard-code
 * `'kind-kubeclaw-e2e-istio'`, a context that only exists on a machine which
 * has run the Istio kind-cluster setup. Everywhere else — including on a
 * perfectly healthy minikube — those files fail 100% of the time with
 * "Kubernetes cluster unreachable: context ... does not exist".
 *
 * It stayed invisible because nearly all of them sit in the serial phase, which
 * has never been run end to end. When six were briefly moved to the parallel
 * phase, the resulting six failures were misread as node-capacity exhaustion
 * (INFRA_LOG §13). They were this bug the whole time.
 *
 * KUBECLAW_E2E_KUBE_CONTEXT exists only for a non-default *minikube profile*
 * (e.g. `minikube -p ci`), which produces a context named after the profile.
 * It is not a way to point the suite at some other cluster type.
 */
const DEFAULT_MINIKUBE_CONTEXT = 'minikube';

export function kubeContext(): string {
  return process.env.KUBECLAW_E2E_KUBE_CONTEXT || DEFAULT_MINIKUBE_CONTEXT;
}
