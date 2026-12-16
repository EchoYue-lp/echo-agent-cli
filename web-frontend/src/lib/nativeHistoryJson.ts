const coordinates = new Set([
  'sequence',
  'through_sequence',
  'first_observed_sequence',
  'publication_event_sequence',
  'settled_event_sequence',
  'turn_status_sequence',
  'output_index',
  'content_index',
]);
const opaque = new Set(['spec', 'args', 'arguments', 'agent_input']);

/** Match the IPC native coordinate projection before JSON.parse can round a u64. */
export function parseNativeHistoryJson(text: string, allIntegers = false): unknown {
  let index = 0;
  const whitespace = () => {
    while (/\s/.test(text[index] ?? '') && index < text.length) index += 1;
  };
  const stringToken = () => {
    const start = index++;
    let escaped = false;
    while (index < text.length) {
      const character = text[index++];
      if (!escaped && character === '"') return text.slice(start, index);
      if (!escaped && character === '\\') escaped = true;
      else escaped = false;
    }
    throw new Error('原生 JSON 字符串未闭合');
  };
  const value = (skip: boolean, key?: string): string => {
    whitespace();
    const character = text[index];
    if (character === '"') return stringToken();
    if (character === '{') {
      index += 1;
      const parts: string[] = [];
      whitespace();
      if (text[index] === '}') {
        index += 1;
        return '{}';
      }
      do {
        whitespace();
        if (text[index] !== '"') throw new Error('原生 JSON 对象键无效');
        const token = stringToken();
        const childKey: unknown = JSON.parse(token);
        if (typeof childKey !== 'string') throw new Error('原生 JSON 对象键无效');
        whitespace();
        if (text[index++] !== ':') throw new Error('原生 JSON 缺少字段值');
        parts.push(`${token}:${value(skip || opaque.has(childKey), childKey)}`);
        whitespace();
        const separator = text[index++];
        if (separator === '}') return `{${parts.join(',')}}`;
        if (separator !== ',') throw new Error('原生 JSON 对象未闭合');
      } while (index < text.length);
    }
    if (character === '[') {
      index += 1;
      const parts: string[] = [];
      whitespace();
      if (text[index] === ']') {
        index += 1;
        return '[]';
      }
      do {
        parts.push(value(skip));
        whitespace();
        const separator = text[index++];
        if (separator === ']') return `[${parts.join(',')}]`;
        if (separator !== ',') throw new Error('原生 JSON 数组未闭合');
      } while (index < text.length);
    }
    const start = index;
    while (index < text.length && !/[\s,}\]]/.test(text[index]!)) index += 1;
    const token = text.slice(start, index);
    if (!token) throw new Error('原生 JSON 值未闭合');
    return (allIntegers || (!skip && key && coordinates.has(key))) &&
      (allIntegers ? /^-?(0|[1-9]\d*)$/ : /^(0|[1-9]\d*)$/).test(token)
      ? `"${token}"`
      : token;
  };
  const projected = value(false);
  whitespace();
  if (index !== text.length) throw new Error('原生 JSON 包含未消费内容');
  return JSON.parse(projected);
}
