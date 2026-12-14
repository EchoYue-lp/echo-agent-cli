import { apiInvoke } from '../lib/tauri-bridge';
import { useChatStore, type PendingHitlRequest } from '../stores/chatStore';
import { isHitlRequestIdentity, sameHitlIdentity } from '../types/api';
import type {
  CurrentGuiHitlPage,
  CurrentGuiHitlScope,
  CurrentGuiHitlSource,
  HitlRequestIdentity,
} from '../types/api';

export const currentGuiHitlBinding = (scope: CurrentGuiHitlScope) =>
  JSON.stringify([scope.workspace_id, scope.workspace_generation, scope.conversation_id]);

function sameScope(left: CurrentGuiHitlScope, right: CurrentGuiHitlScope) {
  return currentGuiHitlBinding(left) === currentGuiHitlBinding(right);
}

function inScope(identity: HitlRequestIdentity, scope: CurrentGuiHitlScope) {
  return (
    identity.scope.workspace_id === scope.workspace_id &&
    identity.scope.conversation_id === scope.conversation_id
  );
}

const object = (value: unknown): value is Record<string, unknown> =>
  typeof value === 'object' && value !== null && !Array.isArray(value);

/** Slice a validated original JSON field without passing its numbers through JS Number. */
function rawField(text: string, path: readonly string[]): string | undefined {
  let cursor = 0;
  const space = () => {
    while (/\s/.test(text[cursor] ?? '') && cursor < text.length) cursor += 1;
  };
  const string = () => {
    const start = cursor++;
    while (cursor < text.length) {
      const char = text[cursor++];
      if (char === '\\') cursor += 1;
      else if (char === '"') break;
    }
    return text.slice(start, cursor);
  };
  let result: string | undefined;
  const read = (at: readonly string[]) => {
    space();
    const start = cursor;
    if (text[cursor] === '{') {
      cursor += 1;
      space();
      while (text[cursor] !== '}') {
        const key: unknown = JSON.parse(string());
        space();
        cursor += 1;
        read([...at, String(key)]);
        space();
        if (text[cursor] !== ',') break;
        cursor += 1;
        space();
      }
      cursor += 1;
    } else if (text[cursor] === '[') {
      cursor += 1;
      space();
      while (text[cursor] !== ']') {
        read([...at, '[]']);
        space();
        if (text[cursor] !== ',') break;
        cursor += 1;
      }
      cursor += 1;
    } else if (text[cursor] === '"') string();
    else while (cursor < text.length && !/[\s,}\]]/.test(text[cursor]!)) cursor += 1;
    if (at.length === path.length && at.every((key, index) => key === path[index]))
      result = text.slice(start, cursor);
  };
  read([]);
  return result;
}

export function currentGuiHitlRequest(source: CurrentGuiHitlSource): PendingHitlRequest {
  const payload: unknown = JSON.parse(source.payload_json);
  if (!object(payload) || !object(payload.event)) throw new Error('原请求正文格式无效');
  const event = payload.event;
  if (
    !isHitlRequestIdentity(event.identity) ||
    !sameHitlIdentity(source.identity, event.identity) ||
    event.request_id !== source.identity.request_id ||
    payload.source !== `${source.identity.kind}_request`
  )
    throw new Error('原请求正文与当前请求身份不一致');
  if (typeof event.prompt !== 'string') throw new Error('原请求缺少问题正文');
  const common = {
    identity: source.identity,
    requestId: source.identity.request_id,
    currentRevision: source.revision,
    sourcePayloadJson: source.payload_json,
    prompt: event.prompt,
  };
  if (source.identity.kind === 'approval') {
    if (typeof event.tool_name !== 'string' || !Object.prototype.hasOwnProperty.call(event, 'args'))
      throw new Error('原确认请求缺少完整操作');
    return {
      ...common,
      kind: 'approval',
      toolName: event.tool_name,
      args: event.args,
      canonicalArgsJson: rawField(source.payload_json, ['event', 'args']),
    };
  }
  if (source.identity.kind === 'input') return { ...common, kind: 'input' };
  if (!Array.isArray(event.options) || !event.options.every((option) => typeof option === 'string'))
    throw new Error('原选择请求缺少完整选项');
  return {
    ...common,
    kind: 'selection',
    options: event.options,
    taskId: typeof event.task_id === 'string' ? event.task_id : undefined,
    context: event.context,
    canonicalContextJson: rawField(source.payload_json, ['event', 'context']),
    phase: typeof event.phase === 'string' ? event.phase : undefined,
  };
}

/** 只读呈现的可注入端口；子会话不写父聊天队列或runStatus。 */
export interface CurrentGuiHitlViewState {
  currentGuiHitl: ReturnType<typeof useChatStore.getState>['currentGuiHitl'];
  pendingHitlRequests: PendingHitlRequest[];
  submittedHitlIdentities: HitlRequestIdentity[];
  enqueueHitlRequest: (request: PendingHitlRequest) => void;
  removeHitlRequest: (identity: HitlRequestIdentity, preserveBusinessState?: boolean) => void;
  markHitlSubmitted: (identity: HitlRequestIdentity) => void;
}
export interface CurrentGuiHitlViewStore {
  getState: () => CurrentGuiHitlViewState;
  setState: (
    change: Partial<
      Pick<
        CurrentGuiHitlViewState,
        'currentGuiHitl' | 'pendingHitlRequests' | 'submittedHitlIdentities'
      >
    >
  ) => void;
}
const parentViewStore: CurrentGuiHitlViewStore = {
  getState: useChatStore.getState,
  setState: (change) => useChatStore.setState(change),
};

/** Current SQL observations authorize the GUI projection; event replay only invalidates it. */
export class CurrentGuiHitlController {
  private disposed = false;
  private ordinal = 0;
  private detailOrdinal = 0;
  private pendingRefresh: Promise<void> | null = null;
  private liveRequests: HitlRequestIdentity[] = [];
  readonly binding: string;
  /** 每个controller一次，refresh不更换；不进入SQL/请求身份。 */
  readonly observationId = crypto.randomUUID();
  readonly scope: CurrentGuiHitlScope;
  private readonly ownsView: () => boolean;
  private readonly viewStore: CurrentGuiHitlViewStore;
  private readonly matchesRequest: (identity: HitlRequestIdentity) => boolean;

  constructor(
    scope: CurrentGuiHitlScope,
    ownsView: () => boolean,
    viewStore: CurrentGuiHitlViewStore = parentViewStore,
    matchesRequest: (identity: HitlRequestIdentity) => boolean = () => true
  ) {
    this.scope = scope;
    this.ownsView = ownsView;
    this.viewStore = viewStore;
    this.matchesRequest = matchesRequest;
    this.binding = currentGuiHitlBinding(scope);
  }

  private owns = () => !this.disposed && this.ownsView();

  private patch(
    change: Partial<NonNullable<ReturnType<typeof useChatStore.getState>['currentGuiHitl']>>
  ) {
    if (!this.owns()) return;
    const state = this.viewStore.getState();
    if (state.currentGuiHitl?.binding !== this.binding) return;
    this.viewStore.setState({ currentGuiHitl: { ...state.currentGuiHitl, ...change } });
  }

  private args() {
    return {
      workspaceId: this.scope.workspace_id,
      workspaceGeneration: this.scope.workspace_generation,
      conversationId: this.scope.conversation_id,
    };
  }

  observeLiveRequest(identity: HitlRequestIdentity): void {
    if (!this.owns() || !inScope(identity, this.scope) || !this.matchesRequest(identity)) return;
    if (!this.liveRequests.some((pending) => sameHitlIdentity(pending, identity)))
      this.liveRequests.push(identity);
    void this.refresh();
  }

  refresh = (): Promise<void> => {
    if (!this.owns()) return Promise.resolve();
    this.ordinal += 1;
    this.detailOrdinal += 1;
    const previous = this.viewStore.getState().currentGuiHitl;
    this.viewStore.setState({
      currentGuiHitl: {
        binding: this.binding,
        scope: this.scope,
        observationId: this.observationId,
        items: previous?.binding === this.binding ? previous.items : [],
        reading: true,
        error: null,
        nextCursor: null,
        hasMore: false,
        loadingIdentity: null,
        detailError: null,
      },
    });
    // Preserve the original form body while disabling it; no old page grants a new revision.
    if (this.pendingRefresh) return this.pendingRefresh;
    this.pendingRefresh = (async () => {
      let observed: number;
      do {
        observed = this.ordinal;
        await this.readPage(null, observed);
        while (this.owns() && observed === this.ordinal && this.liveRequests.length) {
          const identity = this.liveRequests[0]!;
          const state = this.viewStore.getState();
          if (
            !state.currentGuiHitl?.loadingIdentity &&
            !state.pendingHitlRequests.some((request) =>
              sameHitlIdentity(request.identity, identity)
            )
          )
            await this.load(identity);
          if (observed === this.ordinal) this.liveRequests.shift();
        }
      } while (this.owns() && observed !== this.ordinal);
    })().finally(() => {
      this.pendingRefresh = null;
    });
    return this.pendingRefresh;
  };

  private async readPage(cursor: string | null, ordinal: number) {
    try {
      let nextCursor = cursor;
      let page: CurrentGuiHitlPage;
      const visited = new Set(cursor ? [cursor] : []);
      do {
        page = await apiInvoke<CurrentGuiHitlPage>('get_current_gui_hitl_requests', {
          ...this.args(),
          afterCursor: nextCursor,
          limit: 50,
        });
        if (!this.owns() || ordinal !== this.ordinal) return;
        if (
          !page ||
          !sameScope(page, this.scope) ||
          !Array.isArray(page.items) ||
          page.items.length > 50 ||
          typeof page.has_more !== 'boolean' ||
          (page.has_more && (!page.next_cursor || visited.has(page.next_cursor)))
        )
          throw new Error('当前请求页身份或分页回执无效');
        for (const item of page.items) {
          if (
            !isHitlRequestIdentity(item.identity) ||
            !inScope(item.identity, this.scope) ||
            !['pending', 'settled', 'unknown'].includes(item.status) ||
            typeof item.revision !== 'string' ||
            !item.revision ||
            typeof item.gui_eligible !== 'boolean'
          )
            throw new Error('当前请求页缺少原身份或资格');
        }
        if (!page.has_more || page.items.some((item) => this.matchesRequest(item.identity))) break;
        nextCursor = page.next_cursor;
        if (nextCursor) visited.add(nextCursor);
      } while (nextCursor);
      const state = this.viewStore.getState();
      const old = cursor ? (state.currentGuiHitl?.items ?? []) : [];
      const items = [...old];
      for (const item of page.items.filter((candidate) =>
        this.matchesRequest(candidate.identity)
      )) {
        const index = items.findIndex((previous) =>
          sameHitlIdentity(previous.identity, item.identity)
        );
        if (index < 0) items.push(item);
        else items[index] = item;
      }
      const pendingHitlRequests = state.pendingHitlRequests.filter((request) =>
        items.some(
          (item) =>
            item.status === 'pending' &&
            item.gui_eligible &&
            item.revision === request.currentRevision &&
            sameHitlIdentity(item.identity, request.identity)
        )
      );
      this.viewStore.setState({
        pendingHitlRequests,
        currentGuiHitl: {
          binding: this.binding,
          scope: this.scope,
          observationId: this.observationId,
          items,
          reading: false,
          error: null,
          nextCursor: page.next_cursor,
          hasMore: page.has_more,
          loadingIdentity: null,
          detailError: null,
        },
      });
    } catch (cause) {
      if (ordinal === this.ordinal)
        this.patch({
          reading: false,
          error: cause instanceof Error ? cause.message : '当前请求读取失败',
        });
    }
  }

  more = async () => {
    const view = this.viewStore.getState().currentGuiHitl;
    if (
      !this.owns() ||
      view?.binding !== this.binding ||
      view.reading ||
      !view.hasMore ||
      !view.nextCursor
    )
      return;
    this.patch({ reading: true, error: null });
    await this.readPage(view.nextCursor, this.ordinal);
  };

  load = async (identity: HitlRequestIdentity): Promise<boolean> => {
    const view = this.viewStore.getState().currentGuiHitl;
    const item = view?.items.find((value) => sameHitlIdentity(value.identity, identity));
    if (
      !this.owns() ||
      view?.binding !== this.binding ||
      view.reading ||
      view.error ||
      !this.matchesRequest(identity) ||
      !item ||
      item.status !== 'pending' ||
      !item.gui_eligible
    )
      return false;
    const ordinal = this.ordinal;
    const detailOrdinal = ++this.detailOrdinal;
    this.patch({ loadingIdentity: identity, detailError: null });
    try {
      const source = await apiInvoke<CurrentGuiHitlSource>('get_current_gui_hitl_request', {
        ...this.args(),
        identity,
        expectedRevision: item.revision,
      });
      if (!this.owns() || ordinal !== this.ordinal || detailOrdinal !== this.detailOrdinal)
        return false;
      if (
        !source ||
        !sameScope(source, this.scope) ||
        !sameHitlIdentity(source.identity, identity) ||
        source.revision !== item.revision ||
        typeof source.event_id !== 'string' ||
        !source.event_id ||
        typeof source.content_hash !== 'string' ||
        !source.content_hash ||
        typeof source.payload_json !== 'string'
      )
        throw new Error('原请求详情回执与当前资格不一致');
      const request = currentGuiHitlRequest(source);
      const state = this.viewStore.getState();
      const latest = state.currentGuiHitl;
      const current = latest?.items.find((value) => sameHitlIdentity(value.identity, identity));
      // An explicit continuation can replace this same current row while the
      // original source is loading, without changing the refresh ordinal.
      if (
        latest?.binding !== this.binding ||
        latest.reading ||
        latest.error ||
        !current ||
        current.status !== 'pending' ||
        !current.gui_eligible ||
        current.revision !== source.revision
      ) {
        this.patch({ loadingIdentity: null });
        return false;
      }
      if (state.submittedHitlIdentities.some((value) => sameHitlIdentity(value, identity))) {
        this.patch({ loadingIdentity: null });
        return false;
      }
      state.removeHitlRequest(identity, true);
      this.viewStore.getState().enqueueHitlRequest(request);
      this.patch({ loadingIdentity: null });
      return true;
    } catch (cause) {
      if (ordinal === this.ordinal && detailOrdinal === this.detailOrdinal)
        this.patch({
          loadingIdentity: null,
          detailError: {
            identity,
            message: cause instanceof Error ? cause.message : '原请求读取失败',
          },
        });
      return false;
    }
  };

  canSubmit = (identity: HitlRequestIdentity): boolean => {
    const state = this.viewStore.getState();
    const view = state.currentGuiHitl;
    const request = state.pendingHitlRequests.find((value) =>
      sameHitlIdentity(value.identity, identity)
    );
    return (
      this.owns() &&
      this.matchesRequest(identity) &&
      view?.binding === this.binding &&
      !view.reading &&
      !view.error &&
      !!request?.currentRevision &&
      !state.submittedHitlIdentities.some((value) => sameHitlIdentity(value, identity)) &&
      view.items.some(
        (item) =>
          item.status === 'pending' &&
          item.gui_eligible &&
          item.revision === request.currentRevision &&
          sameHitlIdentity(item.identity, identity)
      )
    );
  };

  dispose() {
    this.disposed = true;
    this.ordinal += 1;
    this.detailOrdinal += 1;
  }
}
