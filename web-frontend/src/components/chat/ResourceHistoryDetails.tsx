import type { ChatMessage, NativeHistoryResourceItem } from '../../types/api';
import { useConversationStore } from '../../stores/conversationStore';

function originalImage(item: NativeHistoryResourceItem): string | undefined {
  const url = item.fields['image_url/url'];
  return item.kind === 'image' &&
    item.owned_resource !== true &&
    url?.state === 'loaded' &&
    typeof url.value === 'string'
    ? url.value
    : undefined;
}

/** Original typed resource fields remain readable even when a large field is deferred. */
export function ResourceHistoryDetails({ message }: { message: ChatMessage }) {
  const resources = message.nativeHistory?.resources;
  if (!resources?.length) return null;
  return (
    <div className="space-y-1">
      {resources.flatMap((resource) =>
        resource.page.parts.map((item) => {
          const url = originalImage(item);
          return url ? (
            <img
              key={`${resource.key}:${item.position}`}
              src={url}
              alt="历史消息图片"
              className="max-h-64 max-w-full rounded object-contain"
            />
          ) : null;
        })
      )}
      <details>
        <summary>历史资源详情</summary>
        {resources.map((resource) => (
          <div key={resource.key} className="space-y-1 py-1">
            {resource.page.content_ref && resource.body === undefined && (
              <div className="flex flex-wrap gap-2">
                <span>正文部件尚未读取 · {resource.page.content_ref.bytes} B</span>
                {resource.state === 'loading' ? (
                  <button
                    type="button"
                    onClick={() =>
                      useConversationStore
                        .getState()
                        .cancelHistoryResource(message.id, resource.key)
                    }
                  >
                    取消资源读取
                  </button>
                ) : (
                  <button
                    type="button"
                    onClick={() =>
                      void useConversationStore
                        .getState()
                        .loadHistoryResource(message.id, resource.key)
                    }
                  >
                    读取完整正文部件
                  </button>
                )}
              </div>
            )}
            {(['parts', 'attachments'] as const).flatMap((collection) =>
              resource.page[collection].map((item) => (
                <details key={`${collection}:${item.position}`}>
                  <summary>
                    {collection === 'attachments' ? '附件' : (item.kind ?? '资源')} ·{' '}
                    {item.position}
                  </summary>
                  {Object.entries(item.fields).map(([name, value]) => (
                    <div key={name} className="flex flex-wrap gap-2">
                      <span>{name}</span>
                      {value.state === 'deferred' ? (
                        <button
                          type="button"
                          disabled={resource.state === 'loading'}
                          onClick={() =>
                            void useConversationStore
                              .getState()
                              .loadHistoryResource(message.id, resource.key, {
                                collection,
                                position: item.position,
                                name,
                              })
                          }
                        >
                          读取原字段
                        </button>
                      ) : value.state === 'absent' ? (
                        <span>原字段不存在</span>
                      ) : (
                        <pre className="max-h-40 max-w-full overflow-auto whitespace-pre-wrap break-all text-[11px]">
                          {typeof value.value === 'string'
                            ? value.value
                            : JSON.stringify(value.value)}
                        </pre>
                      )}
                    </div>
                  ))}
                  {item.original_node?.reference?.view_ref && (
                    <button
                      type="button"
                      onClick={() =>
                        void useConversationStore
                          .getState()
                          .loadHistoryMetadataPage(
                            message.id,
                            item.original_node.reference.view_ref
                          )
                      }
                    >
                      查看原资源节点
                    </button>
                  )}
                </details>
              ))
            )}
            {resource.state === 'loading' && (
              <button
                type="button"
                onClick={() =>
                  useConversationStore.getState().cancelHistoryResource(message.id, resource.key)
                }
              >
                取消资源读取
              </button>
            )}
            {resource.error && <p role="status">{resource.error}</p>}
          </div>
        ))}
      </details>
    </div>
  );
}
