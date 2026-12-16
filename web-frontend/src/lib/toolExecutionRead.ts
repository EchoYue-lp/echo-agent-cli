import { toolExecutionApi, type ToolExecutionReadScope } from '../api/endpoints';
import type { ToolExecutionMetadataRef } from '../types/api';

/** Keep canonical JSON text intact; parsing a summary must not round original integers. */
export async function readToolMetadata(
  scope: ToolExecutionReadScope,
  detailRef: string,
  reference: ToolExecutionMetadataRef,
  owns: () => boolean
): Promise<string> {
  if (!Number.isSafeInteger(reference.byte_length) || reference.byte_length < 0)
    throw new Error('元信息缺少精确原长度引用');
  let cursor: string | null = null;
  let bytes = 0;
  const texts: string[] = [];
  const seen = new Set<string>();
  let complete = false;
  while (!complete) {
    const page = await toolExecutionApi.readMetadata(scope, detailRef, reference.part, cursor);
    if (!owns()) throw new Error('工具元信息读取已取消或归属变化');
    const chunk = page.chunks.map((value) => value.text).join('');
    bytes += new TextEncoder().encode(chunk).byteLength;
    if (bytes > reference.byte_length) throw new Error('元信息超过原字节长度');
    texts.push(chunk);
    complete = page.complete;
    if (complete) {
      if (bytes !== reference.byte_length) throw new Error('元信息未闭合原字节长度');
    } else {
      if (!page.next_cursor || seen.has(page.next_cursor) || !chunk)
        throw new Error('元信息读取没有前进');
      cursor = page.next_cursor;
      seen.add(cursor);
    }
  }
  return texts.join('');
}
