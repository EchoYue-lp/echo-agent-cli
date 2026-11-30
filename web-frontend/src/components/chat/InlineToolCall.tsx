import { toolExecutionScope } from '../../lib/toolExecutionScope';
import { memo, useCallback, useEffect, useMemo, useId, useState, useRef } from 'react';
import { AlertTriangle, Copy } from 'lucide-react';
import { toolExecutionApi } from '../../api/endpoints';
import { readToolMetadata } from '../../lib/toolExecutionRead';
import { errorMessage } from '../../lib/tauri-bridge';
import {
  formatToolSummary,
  toolActivityKind,
  toolStatusView,
} from '../../lib/activityPresentation';
import { useToolExecutionStore } from '../../stores/toolExecutionStore';
import { ActivityRow } from './ActivityRow';
import { WorkArrangementResult } from './WorkArrangementResult';
import { isWorkArrangementTool } from '../../lib/workArrangementPresentation';
import {
  transcriptToolExecution,
  type TranscriptToolRecord,
  type ToolExecutionDetailChunk,
  type ToolExecutionDetailManifest,
} from '../../types/api';

interface InlineToolCallProps {
  toolId: string;
  index?: number;
  transcript?: TranscriptToolRecord;
}

const LIVE_DETAIL_AUTOLOAD_CHARS = 256 * 1024;

function formatArgs(args: unknown): string {
  try {
    return JSON.stringify(args, null, 2) ?? String(args ?? '');
  } catch {
    return String(args ?? '');
  }
}

function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${Math.round(bytes / 1024)} KiB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MiB`;
}

function hasIncompleteStreamCapture(
  result: ToolExecutionDetailManifest['result'],
  fullEnvelope: string | undefined
): boolean {
  if (result?.metadata?.stream_capture_complete === 'false') return true;
  if (!fullEnvelope) return false;
  try {
    const parsed: unknown = JSON.parse(fullEnvelope);
    if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) return false;
    const metadata = (parsed as Record<string, unknown>).metadata;
    return (
      metadata !== null &&
      typeof metadata === 'object' &&
      !Array.isArray(metadata) &&
      (metadata as Record<string, unknown>).stream_capture_complete === 'false'
    );
  } catch {
    return false;
  }
}

interface BoundDetailState {
  binding: string | null;
  manifest: ToolExecutionDetailManifest | null;
  chunks: ToolExecutionDetailChunk[];
  cursor: string | null;
  complete: boolean;
  loading: boolean;
  loadError: string | null;
}

function emptyDetail(binding: string | null): BoundDetailState {
  return {
    binding,
    manifest: null,
    chunks: [],
    cursor: null,
    complete: false,
    loading: false,
    loadError: null,
  };
}

export const InlineToolCall = memo(function InlineToolCall({
  toolId,
  transcript,
}: InlineToolCallProps) {
  const tool = useToolExecutionStore((state) =>
    transcript ? transcriptToolExecution(transcript, state.tools) : state.tools[toolId]
  );
  const scope = useMemo(() => (tool ? toolExecutionScope(tool) : undefined), [tool]);
  const bindingKey = tool
    ? JSON.stringify([
        tool.workspace_id,
        tool.workspace_generation ?? null,
        tool.database_id ?? null,
        tool.conversation_id ?? null,
        tool.run_id ?? null,
        tool.owner.kind === 'chat'
          ? ['chat', tool.owner.message_id]
          : ['subagent', tool.owner.subagent_run_id],
        tool.call_id,
        tool.name,
        tool.id,
        tool.detail_ref,
      ])
    : null;
  const [metadataRead, setMetadataRead] = useState<{
    binding: string | null;
    part: 'invocation' | 'result_envelope' | 'result_data';
    text: string;
    loading: boolean;
    error: string | null;
  } | null>(null);
  const [expanded, setExpanded] = useState(false);
  const activityDetailId = useId();
  const [detail, setDetail] = useState<BoundDetailState>(() => emptyDetail(bindingKey));
  const detailRef = useRef(detail);
  const bindingGeneration = useRef(0);
  const activeRequest = useRef<{ binding: string; generation: number } | null>(null);
  const [copied, setCopied] = useState<string | null>(null);
  const [now, setNow] = useState(Date.now());
  const publishDetail = useCallback((next: BoundDetailState) => {
    detailRef.current = next;
    setDetail(next);
  }, []);

  useEffect(() => {
    bindingGeneration.current += 1;
    activeRequest.current = null;
    publishDetail(emptyDetail(bindingKey));
    setMetadataRead(null);
    setCopied(null);
    return () => {
      bindingGeneration.current += 1;
      activeRequest.current = null;
    };
  }, [bindingKey, publishDetail]);

  // A newly rendered binding must never expose the previous binding's data,
  // even before the effect above has reset its local request state.
  const scopedDetail = detail.binding === bindingKey ? detail : emptyDetail(bindingKey);
  const { manifest, chunks, complete, loading, loadError } = scopedDetail;

  useEffect(() => {
    if (tool?.status !== 'running') return;
    const timer = window.setInterval(() => setNow(Date.now()), 250);
    return () => window.clearInterval(timer);
  }, [tool?.status]);

  const loadPage = useCallback(
    async (initial: boolean) => {
      const current = detailRef.current;
      if (
        !tool ||
        !tool.detail_ref ||
        !scope ||
        !bindingKey ||
        current.binding !== bindingKey ||
        activeRequest.current
      )
        return;
      if (current.complete) return;
      const request = { binding: bindingKey, generation: bindingGeneration.current };
      activeRequest.current = request;
      publishDetail({ ...current, loading: true, loadError: null });
      const isCurrent = () =>
        activeRequest.current === request &&
        bindingGeneration.current === request.generation &&
        detailRef.current.binding === request.binding;
      try {
        const [nextManifest, page] = await Promise.all([
          initial || !current.manifest || current.manifest.status !== tool.status
            ? toolExecutionApi.detail(scope, tool.detail_ref)
            : Promise.resolve(current.manifest),
          toolExecutionApi.readOutput(scope, tool.detail_ref, initial ? null : current.cursor),
        ]);
        if (!isCurrent()) return;
        if (nextManifest.id !== tool.id) throw new Error('工具详情与当前执行身份不一致');
        publishDetail({
          ...detailRef.current,
          manifest: nextManifest,
          chunks: initial ? page.chunks : [...detailRef.current.chunks, ...page.chunks],
          cursor: page.next_cursor ?? null,
          complete: page.complete,
        });
      } catch (error) {
        if (!isCurrent()) return;
        publishDetail({ ...detailRef.current, loadError: errorMessage(error) });
      } finally {
        if (isCurrent()) {
          activeRequest.current = null;
          publishDetail({ ...detailRef.current, loading: false });
        }
      }
    },
    [bindingKey, publishDetail, scope, tool]
  );

  useEffect(() => {
    if (!expanded || manifest || loadError || !tool?.detail_ref) return;
    void loadPage(true);
  }, [expanded, loadError, loadPage, manifest, tool]);

  useEffect(() => {
    const loadedCharacters = chunks.reduce((total, chunk) => total + chunk.text.length, 0);
    if (
      !expanded ||
      !tool?.detail_ref ||
      tool.status !== 'running' ||
      loadError ||
      loadedCharacters >= LIVE_DETAIL_AUTOLOAD_CHARS
    ) {
      return;
    }
    const timer = window.setInterval(() => void loadPage(false), 500);
    return () => window.clearInterval(timer);
  }, [chunks, expanded, loadError, loadPage, tool]);

  useEffect(() => {
    if (
      !expanded ||
      !tool?.detail_ref ||
      tool.status === 'running' ||
      manifest?.status !== 'running'
    ) {
      return;
    }
    void loadPage(false);
  }, [expanded, loadPage, manifest?.status, tool]);

  if (!tool && !transcript) return null;

  const status = tool?.status ?? 'unknown';
  const name = tool?.name ?? transcript?.name ?? '工具记录';
  // 只有仍在执行时才能用当前时间；终态缺失计时证据不能显示“活到现在”的假耗时。
  const durationMs = tool
    ? (tool.duration_ms ??
      (tool.finished_at != null
        ? Math.max(0, tool.finished_at - tool.started_at)
        : tool.status === 'running'
          ? Math.max(0, now - tool.started_at)
          : null))
    : null;
  const duration = durationMs == null ? null : durationMs / 1000;
  const currentManifest = tool && manifest?.id === tool.id ? manifest : null;
  const scopedMetadata = metadataRead?.binding === bindingKey ? metadataRead : null;
  const incompleteStreamCapture = hasIncompleteStreamCapture(
    currentManifest?.result ?? null,
    scopedMetadata?.part === 'result_envelope' ? scopedMetadata.text : undefined
  );
  const originalArgs =
    scopedMetadata?.part === 'invocation' && scopedMetadata.text
      ? scopedMetadata.text
      : currentManifest?.canonical_invocation_json;
  const argsText = originalArgs ?? '完整参数尚未读取';
  const outputText = chunks.map((chunk) => `[${chunk.channel}]\n${chunk.text}`).join('\n');
  // 摘要优先使用后端从完整调用派生的字段；旧记录缺失时回退到 args_preview。
  const summary = formatToolSummary(name, tool?.display_detail, tool?.args_preview);
  const loadedCharacters = chunks.reduce((total, chunk) => total + chunk.text.length, 0);
  const liveLoadingPaused = status === 'running' && loadedCharacters >= LIVE_DETAIL_AUTOLOAD_CHARS;

  const loadMetadata = async (part: 'invocation' | 'result_envelope' | 'result_data') => {
    if (!tool || !scope || !currentManifest || scopedMetadata?.loading) return;
    const generation = bindingGeneration.current;
    const owns = () =>
      bindingGeneration.current === generation && detailRef.current.binding === bindingKey;
    setMetadataRead({ binding: bindingKey, part, text: '', loading: true, error: null });
    try {
      const reference =
        part === 'invocation'
          ? currentManifest.invocation_ref
          : part === 'result_data'
            ? currentManifest.result?.data_ref
            : currentManifest.result?.envelope_ref;
      if (!reference) throw new Error('元信息缺少原引用');
      const text = await readToolMetadata(scope, tool.detail_ref, reference, owns);
      const value: unknown = JSON.parse(text);
      if (!value || typeof value !== 'object' || Array.isArray(value))
        throw new Error('元信息原件不是对象');
      if (part === 'invocation' && (value as { name?: unknown }).name !== tool.name)
        throw new Error('元信息不属于该工具调用');
      if (owns()) setMetadataRead({ binding: bindingKey, part, text, loading: false, error: null });
    } catch (error) {
      if (owns())
        setMetadataRead({
          binding: bindingKey,
          part,
          text: '',
          loading: false,
          error: errorMessage(error),
        });
    }
  };

  const copyText = async (text: string, label: string) => {
    const generation = bindingGeneration.current;
    await navigator.clipboard.writeText(text);
    if (bindingGeneration.current !== generation || detailRef.current.binding !== bindingKey)
      return;
    setCopied(label);
    window.setTimeout(() => {
      if (bindingGeneration.current === generation) setCopied(null);
    }, 1500);
  };

  return (
    <ActivityRow
      kind={toolActivityKind(name)}
      summary={summary}
      status={toolStatusView(tool?.status ?? null)}
      title={`${name} · ${summary}`}
      trailing={
        duration != null ? (
          <span className="shrink-0 tabular-nums text-[11px] text-[var(--text-tertiary)]">
            {duration.toFixed(1)}s
          </span>
        ) : null
      }
      expanded={expanded}
      onToggle={() => setExpanded((value) => !value)}
      detailId={activityDetailId}
    >
      <div className="chat-tool-details min-w-0 text-[13px]">
        {tool?.detail_ref && !scope && <p>原工具详情来源尚未核对；保留摘要。</p>}
        {!tool?.detail_ref && !transcript && (
          <div className="text-[12px] text-[var(--text-tertiary)]">仅保留工具执行摘要</div>
        )}
        {transcript && (
          <section className="mb-3 space-y-2 text-[12px] text-[var(--text-secondary)]">
            {!tool && <p>状态未恢复；以下仅为原始请求与会话记录。</p>}
            {transcript.sourceKind === 'imported_declaration' && (
              <p>原会话导入的工具声明；执行状态以原工具记录为准。</p>
            )}
            {transcript.requestedArgumentsRef && transcript.requestedArguments === undefined && (
              <p>原参数尚未读取，可从消息补充继续读取。</p>
            )}
            {transcript.requestedArguments != null && (
              <section>
                <div className="mb-1 text-[var(--text-tertiary)]">原始请求参数</div>
                <pre className="max-h-64 overflow-auto whitespace-pre-wrap break-words">
                  {transcript.requestedArguments}
                </pre>
              </section>
            )}
            {transcript.recordedOutput != null && (
              <section>
                <div className="mb-1 text-[var(--text-tertiary)]">原始记录正文</div>
                <pre className="max-h-96 overflow-auto whitespace-pre-wrap break-words">
                  {transcript.recordedOutput}
                </pre>
              </section>
            )}
          </section>
        )}
        {loadError && (
          <div className="mb-2 flex items-center gap-1.5 text-[var(--color-error)]">
            <AlertTriangle size={11} />
            <span>{loadError}</span>
            <button type="button" disabled={loading} onClick={() => void loadPage(true)}>
              重试加载
            </button>
          </div>
        )}
        {currentManifest && (
          <>
            <section className="mb-3">
              <div className="mb-1 flex items-center justify-between text-[12px] uppercase text-[var(--text-tertiary)]">
                <span>参数</span>
                <button
                  type="button"
                  disabled={!originalArgs}
                  onClick={() => copyText(argsText, 'args')}
                >
                  {copied === 'args' ? '已复制' : '复制'}
                </button>
              </div>
              <pre className="max-h-64 overflow-auto whitespace-pre-wrap break-words bg-[var(--bg-code)] p-2 text-[12px] leading-relaxed text-[var(--color-code-text)]">
                {argsText}
              </pre>
              {currentManifest.invocation_ref && (
                <button
                  type="button"
                  disabled={scopedMetadata?.loading}
                  onClick={() => void loadMetadata('invocation')}
                >
                  读取完整原参数 JSON
                </button>
              )}
            </section>

            {tool &&
              isWorkArrangementTool(tool.name) &&
              currentManifest.result?.success &&
              currentManifest.result.data_present && (
                <WorkArrangementResult
                  tool={tool}
                  json={
                    scopedMetadata?.part === 'result_data' && scopedMetadata.text
                      ? scopedMetadata.text
                      : currentManifest.result.data_deferred
                        ? null
                        : currentManifest.result.data_json
                  }
                  deferred={currentManifest.result.data_deferred}
                  loading={scopedMetadata?.part === 'result_data' && scopedMetadata.loading}
                  error={scopedMetadata?.part === 'result_data' ? scopedMetadata.error : null}
                  onRead={() => void loadMetadata('result_data')}
                />
              )}

            <section>
              <div className="mb-1 flex items-center justify-between text-[12px] uppercase text-[var(--text-tertiary)]">
                <span>
                  输出 · {formatBytes(currentManifest.output_bytes)}
                  {currentManifest.result?.truncated ? ' · Agent 上下文已截断' : ''}
                </span>
                {outputText && (
                  <button type="button" onClick={() => copyText(outputText, 'output')}>
                    {copied === 'output' ? '已复制' : <Copy size={10} />}
                  </button>
                )}
              </div>
              {incompleteStreamCapture && (
                <p role="status" className="mb-2 text-[12px] text-[var(--text-secondary)]">
                  流式日志未完整保存；工具结果和状态按原始记录显示。
                </p>
              )}
              {currentManifest.result?.failure && (
                <div className="mb-2 border-l-2 border-[var(--color-error)] pl-2 text-[12px] text-[var(--text-secondary)]">
                  {currentManifest.result.failure.category} ·{' '}
                  {currentManifest.result.failure.recovery}
                </div>
              )}
              {currentManifest.result &&
                Object.keys(currentManifest.result.metadata ?? {}).length > 0 && (
                  <details className="mb-2 text-[12px] text-[var(--text-secondary)]">
                    <summary className="cursor-pointer text-[var(--text-tertiary)]">
                      metadata
                    </summary>
                    <pre className="mt-1 overflow-auto whitespace-pre-wrap break-words bg-[var(--bg-code)] p-2 text-[12px] leading-relaxed text-[var(--color-code-text)]">
                      {formatArgs(currentManifest.result.metadata)}
                    </pre>
                  </details>
                )}
              {(currentManifest.result?.failure_deferred ||
                currentManifest.result?.metadata_deferred ||
                currentManifest.result?.kind_deferred ||
                currentManifest.result?.mime_type_deferred) && (
                <p role="status" className="text-[11px]">
                  诊断信息未完整读取；输出仍沿独立分页。
                </p>
              )}
              {currentManifest.result?.envelope_ref && (
                <button
                  type="button"
                  disabled={scopedMetadata?.loading}
                  onClick={() => void loadMetadata('result_envelope')}
                >
                  读取完整诊断 JSON
                </button>
              )}
              {metadataRead?.binding === bindingKey && metadataRead.error && (
                <p role="status">{metadataRead.error}</p>
              )}
              {metadataRead?.binding === bindingKey &&
                metadataRead.part === 'result_envelope' &&
                metadataRead.text && (
                  <pre className="max-h-64 overflow-auto whitespace-pre-wrap break-words text-[11px]">
                    {metadataRead.text}
                  </pre>
                )}
              <div className="max-h-96 space-y-2 overflow-auto bg-[var(--bg-code)] p-2">
                {chunks.map((chunk, index) => (
                  <section key={`${chunk.channel}-${index}`}>
                    <div className="mb-0.5 text-[12px] text-[var(--text-tertiary)]">
                      {chunk.channel}
                    </div>
                    <pre className="whitespace-pre-wrap break-words text-[12px] leading-relaxed text-[var(--color-code-text)]">
                      {chunk.text}
                    </pre>
                  </section>
                ))}
                {chunks.length === 0 && !loading && (
                  <div className="text-[12px] text-[var(--text-tertiary)]">暂无输出</div>
                )}
              </div>
              {liveLoadingPaused && (
                <div className="mt-2 text-[12px] text-[var(--text-tertiary)]">
                  实时加载已暂停，避免长日志占满页面内存。
                </div>
              )}
              {!complete && (status !== 'running' || liveLoadingPaused) && (
                <button
                  type="button"
                  onClick={() => void loadPage(false)}
                  disabled={loading}
                  className="mt-2 text-[12px] text-[var(--accent)]"
                >
                  {loading ? '加载中...' : '加载更多'}
                </button>
              )}
            </section>
          </>
        )}
        {loading && !manifest && (
          <div className="text-[12px] text-[var(--text-tertiary)]">正在加载完整信息...</div>
        )}
      </div>
    </ActivityRow>
  );
});
