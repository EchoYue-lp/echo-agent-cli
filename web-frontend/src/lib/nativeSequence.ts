/** 历史 IPC 使用精确十进制字符串；实时安全整数在边界归一为同一逻辑值。 */
export type NativeSequence = string | number;

export function nativeSequence(value: unknown): bigint | undefined {
  if (typeof value === 'number') {
    return Number.isSafeInteger(value) && value >= 0 ? BigInt(value) : undefined;
  }
  if (typeof value !== 'string' || !/^(0|[1-9]\d*)$/.test(value)) return undefined;
  const parsed = BigInt(value);
  return parsed <= 18446744073709551615n ? parsed : undefined;
}

export function compareNativeSequence(left: unknown, right: unknown): number | undefined {
  const a = nativeSequence(left);
  const b = nativeSequence(right);
  return a === undefined || b === undefined ? undefined : a < b ? -1 : a > b ? 1 : 0;
}

export function sameNativeSequence(left: unknown, right: unknown): boolean {
  return compareNativeSequence(left, right) === 0;
}
