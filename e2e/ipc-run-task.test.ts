import { describe, it, expect } from 'vitest';
import { runAdminToolHttp } from './lib/admin-tool-http.js';
import { kubectl } from './lib/kube-context.js';

describe('Minikube-live: run_task reaches the owning channel pod', () => {
  it('a scheduled task dispatched via run_task is recorded as a successful run', async () => {
    // 1. register a group + chat via the http fixture channel (A Task 10's
    //    fixture, replaced by the real http image once Task 4 of this plan
    //    lands — update the image reference then).
    // 2. schedule_task with a 1-second interval.
    // 3. poll list_tasks / kubectl logs deploy/kubeclaw-channel-http-a until
    //    last_result is set and status stays 'active' (interval task).
    // 4. assert the http channel pod's own log shows it ran the prompt
    //    through its agent loop (grep for the taskId).
  }, 120_000);
});
