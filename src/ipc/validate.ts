import {
  fromJson,
  type DescMessage,
  type MessageShape,
} from '@bufbuild/protobuf';
import {
  ScheduleTaskRequestSchema,
  ListTasksRequestSchema,
  CancelTaskRequestSchema,
  PauseTaskRequestSchema,
  InstallCapabilityRequestSchema,
  RemoveCapabilityRequestSchema,
  ListCapabilitiesRequestSchema,
  SecretAddRequestSchema,
  SecretRemoveRequestSchema,
  SecretListRequestSchema,
  CatalogListRequestSchema,
  GroupCapabilityAddRequestSchema,
  GroupCapabilityListRequestSchema,
  GroupCapabilityRemoveRequestSchema,
  JobCancelRequestSchema,
  JobLogsRequestSchema,
  TaskRunReportRequestSchema,
} from '../gen/kubeclaw/channel/v1/task_requests_pb.js';

export class IpcValidationError extends Error {
  constructor(
    public readonly stream: string,
    reason: string,
  ) {
    super(`invalid message on ${stream}: ${reason}`);
    this.name = 'IpcValidationError';
  }
}

/** Parse a flat Redis field bag (all values strings) as proto3 JSON, strictly. */
export function parseFields<D extends DescMessage>(
  schema: D,
  stream: string,
  fields: Record<string, string>,
): MessageShape<D> {
  try {
    return fromJson(schema, fields, { ignoreUnknownFields: false });
  } catch (err) {
    throw new IpcValidationError(stream, (err as Error).message);
  }
}

const TASK_REQUEST_SCHEMAS = {
  schedule_task: ScheduleTaskRequestSchema,
  list_tasks: ListTasksRequestSchema,
  cancel_task: CancelTaskRequestSchema,
  pause_task: PauseTaskRequestSchema,
  install_capability: InstallCapabilityRequestSchema,
  remove_capability: RemoveCapabilityRequestSchema,
  list_capabilities: ListCapabilitiesRequestSchema,
  'secret.add': SecretAddRequestSchema,
  'secret.remove': SecretRemoveRequestSchema,
  'secret.list': SecretListRequestSchema,
  'catalog.list': CatalogListRequestSchema,
  'capability.add': GroupCapabilityAddRequestSchema,
  'capability.list': GroupCapabilityListRequestSchema,
  'capability.remove': GroupCapabilityRemoveRequestSchema,
  'job.cancel': JobCancelRequestSchema,
  'job.logs': JobLogsRequestSchema,
  task_run_report: TaskRunReportRequestSchema,
} as const;

export type TaskRequestType = keyof typeof TASK_REQUEST_SCHEMAS;

export type ParsedTaskRequest = {
  [K in TaskRequestType]: {
    type: K;
    body: MessageShape<(typeof TASK_REQUEST_SCHEMAS)[K]>;
  };
}[TaskRequestType];

const TASK_REQUEST_STREAM = 'kubeclaw:task-requests';

export function parseTaskRequest(
  fields: Record<string, string>,
): ParsedTaskRequest {
  const type = fields.type as TaskRequestType | undefined;
  if (!type || !Object.hasOwn(TASK_REQUEST_SCHEMAS, type)) {
    throw new IpcValidationError(
      TASK_REQUEST_STREAM,
      `unknown type ${JSON.stringify(fields.type)}`,
    );
  }
  const body = parseFields(
    TASK_REQUEST_SCHEMAS[type],
    TASK_REQUEST_STREAM,
    fields,
  );
  return { type, body } as ParsedTaskRequest;
}
