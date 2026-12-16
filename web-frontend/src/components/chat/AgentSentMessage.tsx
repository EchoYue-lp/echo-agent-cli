import { toolExecutionScope } from '../../lib/toolExecutionScope';
import { useEffect, useMemo, useRef, useState } from 'react';
import { readToolMetadata } from '../../lib/toolExecutionRead';
import { toolExecutionApi } from '../../api/endpoints';
import { sentAgentReceipt, receiptConversation } from '../../lib/agentCommunication';
import { openAgentConversation } from '../../lib/openAgentConversation';
import { useToastStore } from '../../stores/toastStore';
import type {
  ToolExecution,
  ToolExecutionDetailManifest,
  TranscriptToolRecord,
} from '../../types/api';
import { InlineToolCall } from './InlineToolCall';
import { ActivityRow } from './ActivityRow';

/** A compact observation of one exact persisted tool result; never parse output strings. */
export function AgentSentMessage({
  tool,
  transcript,
}: {
  tool: ToolExecution;
  transcript?: TranscriptToolRecord;
}) {
  const scope = useMemo(() => toolExecutionScope(tool), [tool]);
  const binding = JSON.stringify([
    tool.workspace_id,
    tool.workspace_generation ?? null,
    tool.database_id ?? null,
    tool.conversation_id,
    tool.id,
    tool.call_id,
    tool.detail_ref,
    tool.status,
  ]);
  const [detail, setDetail] = useState<{
    binding: string;
    manifest: ToolExecutionDetailManifest;
  } | null>(null);
  const readGeneration = useRef(0);
  const [dataRead, setDataRead] = useState<{
    binding: string;
    json: string;
    loading: boolean;
    error: string | null;
  } | null>(null);
  useEffect(() => {
    readGeneration.current += 1;
    let current = true;
    if (tool.status === 'succeeded' && tool.detail_ref && scope) {
      void toolExecutionApi
        .detail(scope, tool.detail_ref)
        .then((manifest) => {
          if (
            current &&
            manifest.id === tool.id &&
            (!manifest.invocation || manifest.invocation.name === tool.name)
          )
            setDetail({ binding, manifest });
        })
        .catch(() => {
          /* The original tool row retains failure/detail access. */
        });
    }
    return () => {
      current = false;
      readGeneration.current += 1;
    };
  }, [binding, scope, tool.workspace_id, tool.detail_ref, tool.id, tool.name, tool.status]);
  const manifest = detail?.binding === binding ? detail.manifest : null;
  const scopedRead = dataRead?.binding === binding ? dataRead : null;
  const receipt = sentAgentReceipt(manifest, tool.name, scopedRead?.json || undefined);
  const target = receipt ? receiptConversation(receipt) : null;
  const loadReceipt = async () => {
    const reference = manifest?.result?.data_ref;
    if (!manifest || !scope || !reference || scopedRead?.loading) return;
    const generation = readGeneration.current;
    const owns = () => generation === readGeneration.current;
    setDataRead({ binding, json: '', loading: true, error: null });
    try {
      const json = await readToolMetadata(scope, tool.detail_ref, reference, owns);
      if (!owns()) return;
      if (!sentAgentReceipt(manifest, tool.name, json))
        throw new Error('原结果未提供可导航的消息投递记录');
      setDataRead({ binding, json, loading: false, error: null });
    } catch (error) {
      if (owns())
        setDataRead({
          binding,
          json: '',
          loading: false,
          error: error instanceof Error ? error.message : String(error),
        });
    }
  };
  if (!receipt || !target)
    return (
      <>
        <InlineToolCall toolId={tool.id} transcript={transcript} />
        {manifest?.result?.data_deferred && (
          <button
            type="button"
            disabled={scopedRead?.loading}
            className="ml-5 text-xs text-[var(--text-tertiary)]"
            onClick={() => void loadReceipt()}
          >
            读取消息投递记录
          </button>
        )}
        {scopedRead?.error && (
          <p role="status" className="ml-5 text-xs">
            {scopedRead.error}
          </p>
        )}
      </>
    );
  const label = ['failed', 'rejected', 'cancelled'].includes(receipt.outcome ?? '')
    ? '消息投递失败'
    : receipt.outcome === 'unknown'
      ? '消息投递记录'
      : '已发送消息到会话';
  return (
    <div
      className="my-1 min-w-0 text-xs text-[var(--text-tertiary)]"
      data-agent-sent={receipt.message_id ?? undefined}
    >
      <ActivityRow
        kind="message"
        summary={`${label} · ${target.conversation_id}`}
        onActivate={() => {
          void openAgentConversation(target).catch((error: unknown) =>
            useToastStore
              .getState()
              .addToast('error', error instanceof Error ? error.message : '打开目标会话失败')
          );
        }}
        trailing={
          <span className="shrink-0">
            {receipt.phase}
            {receipt.outcome ? ` · ${receipt.outcome}` : ''}
          </span>
        }
      />
      <details className="ml-5">
        <summary className="cursor-pointer py-1">消息工具详情</summary>
        {receipt.detail && <p className="whitespace-pre-wrap break-words py-1">{receipt.detail}</p>}
        <InlineToolCall toolId={tool.id} transcript={transcript} />
      </details>
    </div>
  );
}
