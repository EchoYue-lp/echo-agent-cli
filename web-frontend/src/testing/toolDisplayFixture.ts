import type { ToolExecutionCanonicalManifest, ToolExecutionDetailManifest } from '../types/api';

/** Synthetic consumer fixture. Real IPC producer qualification uses its exported fixture separately. */
export function toolDisplayFixture(
  canonical: ToolExecutionCanonicalManifest
): ToolExecutionDetailManifest {
  const invocation = JSON.stringify(canonical.invocation);
  const result = canonical.result;
  const data =
    result?.data === undefined || result.data === null ? null : JSON.stringify(result.data);
  const envelope = result
    ? JSON.stringify({
        kind: result.kind,
        success: result.success,
        failure: result.failure ?? null,
        truncated: result.truncated,
        mime_type: result.mime_type ?? null,
        artifact: null,
        metadata: result.metadata,
        effects: [],
      })
    : null;
  return {
    ...canonical,
    canonical_invocation_json: invocation,
    invocation_ref: {
      part: 'invocation',
      byte_length: new TextEncoder().encode(invocation).byteLength,
    },
    result:
      result && envelope
        ? {
            kind: result.kind,
            kind_tag: result.kind.kind_type,
            kind_deferred: false,
            success: result.success,
            truncated: result.truncated,
            mime_type: result.mime_type ?? null,
            mime_type_deferred: false,
            artifact: null,
            failure: result.failure ?? null,
            failure_deferred: false,
            metadata: result.metadata,
            metadata_deferred: false,
            output_present: result.output.length > 0,
            error_present: result.error != null,
            data_present: result.data != null,
            data_json: data,
            data_deferred: false,
            data_ref:
              data === null
                ? null
                : { part: 'result_data', byte_length: new TextEncoder().encode(data).byteLength },
            canonical_result_deferred: true,
            envelope_ref: {
              part: 'result_envelope',
              byte_length: new TextEncoder().encode(envelope).byteLength,
            },
          }
        : null,
  };
}
