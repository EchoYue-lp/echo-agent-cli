import { useEffect, useRef, useState } from 'react';
import type { ChatMessage, ConversationHistoryMessageRef } from '../../types/api';
import { useConversationStore } from '../../stores/conversationStore';

/** 原字段的只读详情与已批准正文分开；读取元信息不授予正文发布资格。 */
export function NativeHistoryDetails({ message }: { message: ChatMessage }) {
  const [text, setText] = useState<string | null>(null);
  const [reading, setReading] = useState(false);
  const readGeneration = useRef(0);
  useEffect(() => {
    readGeneration.current += 1;
    setText(null);
    setReading(false);
    return () => {
      readGeneration.current += 1;
    };
  }, [message.id, message.historySnapshotId]);
  const native = message.nativeHistory;
  const root = native?.info.metadata_extensions?.reference.view_ref;
  const view = native?.metadataView;
  if (!root && !view) return null;
  const read = async (reference: ConversationHistoryMessageRef) => {
    const generation = ++readGeneration.current;
    setReading(true);
    const value = await useConversationStore
      .getState()
      .readHistoryMetadataValue(message.id, reference);
    if (generation !== readGeneration.current) return;
    setText(value ?? '原字段暂不可读，请重试；已显示的正文保留。');
    setReading(false);
  };
  return (
    <details className="py-1 text-xs text-[var(--text-tertiary)]">
      <summary
        onClick={() => {
          if (!view) void useConversationStore.getState().loadHistoryMetadataPage(message.id);
        }}
      >
        来源详情
      </summary>
      {view?.error && <p role="status">{view.error}</p>}
      {view?.path && root && (
        <button
          type="button"
          onClick={() =>
            void useConversationStore.getState().loadHistoryMetadataPage(message.id, root)
          }
        >
          返回来源根目录
        </button>
      )}
      <ul>
        {view?.nodes.map((node) => (
          <li key={`${node.path}:${node.position}`} className="flex flex-wrap gap-2">
            <span>
              {node.name ?? node.path} · {node.kind}
            </span>
            {node.child_count !== null && (
              <button
                type="button"
                disabled={view.loading}
                onClick={() =>
                  void useConversationStore
                    .getState()
                    .loadHistoryMetadataPage(message.id, node.reference.view_ref)
                }
              >
                展开
              </button>
            )}
            {node.value?.reference && (
              <button
                type="button"
                disabled={reading}
                onClick={() => void read(node.value!.reference!)}
              >
                读取原字段
              </button>
            )}
            {node.kind === 'native' || node.kind === 'projection' ? (
              <span>原类型引用保留，未转为普通正文</span>
            ) : null}
          </li>
        ))}
      </ul>
      {view?.hasMore && (
        <button
          type="button"
          disabled={view.loading}
          onClick={() =>
            void useConversationStore
              .getState()
              .loadHistoryMetadataPage(message.id, view.reference, true)
          }
        >
          更多来源字段
        </button>
      )}
      {text !== null && (
        <pre className="max-h-64 overflow-auto whitespace-pre-wrap break-all text-[11px]">
          {text}
        </pre>
      )}
    </details>
  );
}
