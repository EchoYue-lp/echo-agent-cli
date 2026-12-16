import { beforeEach, describe, expect, it } from 'vitest';
import { useChatPreviewStore } from './chatPreviewStore';
import { useChatStore } from './chatStore';
import { useTaskRuntimeStore } from './taskRuntimeStore';
import { chatMessagesToSaved } from './conversationStore';
import { PREVIEW_LIMITS } from '../types/chatPreview';
import {
  previewOwner,
  previewRequest,
  previewBegin,
  previewText,
  previewEvent,
  previewCanonical,
} from '../testing/chatPreviewFixture';

beforeEach(() => {
  useChatPreviewStore.setState(useChatPreviewStore.getInitialState(), true);
  useChatStore.getState().clearMessages();
  useTaskRuntimeStore.getState().reset();
});

describe('nonpersisted assistant preview', () => {
  it('shows plaintext before a canonical barrier without writing history, Ready, HITL or Task state', () => {
    useChatStore.setState({
      messages: [{ id: previewOwner.message_id, role: 'assistant', content: '', timestamp: 1 }],
    });
    const chat = useChatStore.getState();
    const task = useTaskRuntimeStore.getState();
    useChatPreviewStore.getState().arm(previewOwner);
    expect(useChatPreviewStore.getState().accept(previewBegin())).toBe(true);
    expect(useChatPreviewStore.getState().accept(previewText())).toBe(true);
    expect(useChatPreviewStore.getState().blocks[0]?.text).toBe('临时中文🙂');
    expect(useChatStore.getState()).toBe(chat);
    expect(useTaskRuntimeStore.getState()).toBe(task);
    expect(JSON.stringify(chatMessagesToSaved(chat.messages))).not.toContain('临时中文');
    expect(chat.messages[0]?.finalAnswerConfirmed).toBeUndefined();
    expect(chat.pendingHitlRequests).toEqual([]);
  });

  it('requires a real arm and Begin before any Text and refuses opaque objects', () => {
    expect(useChatPreviewStore.getState().accept(previewBegin())).toBe(false);
    useChatPreviewStore.getState().arm(previewOwner);
    expect(useChatPreviewStore.getState().accept(previewText())).toBe(false);
    expect(useChatPreviewStore.getState().accept(previewBegin())).toBe(true);
    const malformed = previewText();
    expect(
      useChatPreviewStore.getState().accept({
        ...malformed,
        preview: { ...malformed.preview, delta: { reasoning: 'private' } },
      })
    ).toBe(false);
    expect(useChatPreviewStore.getState().blocks).toEqual([]);
  });

  it.each([
    'workspace_id',
    'workspace_generation',
    'database_id',
    'conversation_id',
    'observation_id',
  ] as const)('rejects a mixed %s after the original Begin latch', (field) => {
    useChatPreviewStore.getState().arm(previewOwner);
    useChatPreviewStore.getState().accept(previewBegin());
    const mixed = { ...previewText(), [field]: 'foreign' };
    expect(useChatPreviewStore.getState().accept(mixed)).toBe(false);
    expect(useChatPreviewStore.getState().blocks).toEqual([]);
  });

  it.each([
    'turn_id',
    'message_id',
    'execution_id',
    'stream_id',
    'run_id',
    'parent_event_id',
  ] as const)('rejects a mixed framework identity %s after the original latch', (field) => {
    useChatPreviewStore.getState().arm(previewOwner);
    useChatPreviewStore.getState().accept(previewBegin());
    const value = previewText();
    expect(
      useChatPreviewStore
        .getState()
        .accept({ ...value, identity: { ...value.identity, [field]: 'foreign' } })
    ).toBe(false);
  });

  it('retires a rejected request and only opens a strictly higher model request index', () => {
    const store = useChatPreviewStore.getState();
    store.arm(previewOwner);
    store.accept(previewBegin());
    store.accept(previewText());
    expect(
      store.accept(
        previewEvent({ kind: 'reset', request: previewRequest, reason: 'critic_rejected' })
      )
    ).toBe(true);
    expect(store.accept(previewBegin())).toBe(false);
    expect(store.accept(previewText())).toBe(false);
    const successor = { request_id: 'next-model-request', request_index: '2' };
    expect(store.accept(previewEvent({ kind: 'begin', request: successor }))).toBe(true);
    expect(store.accept(previewText())).toBe(false);
    expect(
      store.accept(
        previewEvent({
          kind: 'text',
          request: successor,
          source_request_id: 'next-provider',
          block_id: 'next-block',
          piece_index: '0',
          delta: '新的临时正文',
        })
      )
    ).toBe(true);
  });

  it('preserves exact large indices, rejects unsafe numbers, and does not double-append a repeated piece', () => {
    const store = useChatPreviewStore.getState();
    store.arm(previewOwner);
    const request = { request_id: 'large', request_index: '18446744073709551614' };
    expect(store.accept(previewEvent({ kind: 'begin', request }))).toBe(true);
    const text = previewEvent({
      kind: 'text',
      request,
      source_request_id: 'provider',
      block_id: 'block',
      piece_index: '9007199254740993',
      delta: '首片',
    });
    expect(store.accept(text)).toBe(true);
    expect(store.accept(text)).toBe(false);
    expect(
      store.accept({
        ...text,
        preview: { ...text.preview, piece_index: Number.MAX_SAFE_INTEGER + 1 },
      })
    ).toBe(false);
    expect(useChatPreviewStore.getState().blocks[0]?.text).toBe('首片');
  });

  it('canonical same-source content replaces a draft and its late Text/Begin cannot recreate that block', () => {
    const store = useChatPreviewStore.getState();
    store.arm(previewOwner);
    store.accept(previewBegin());
    store.accept(previewText());
    store.canonical(previewCanonical());
    expect(useChatPreviewStore.getState().blocks).toEqual([]);
    expect(store.accept(previewText('晚片', '1'))).toBe(false);
    expect(store.accept(previewBegin())).toBe(false);
  });

  it.each([null, 'execution-original'] as const)(
    'locks the original execution identity exactly, including explicit null: %s',
    (executionId) => {
      const store = useChatPreviewStore.getState();
      store.arm(previewOwner);
      const begin = previewBegin();
      begin.identity.execution_id = executionId;
      expect(store.accept(begin)).toBe(true);
      expect(useChatPreviewStore.getState().executionId).toBe(executionId);
      const text = previewText();
      text.identity.execution_id = executionId;
      expect(store.accept(text)).toBe(true);
      const otherExecution = executionId === null ? 'execution-original' : null;
      expect(
        store.accept({ ...text, identity: { ...text.identity, execution_id: otherExecution } })
      ).toBe(false);
      for (const invalid of ['', undefined])
        expect(
          store.accept({ ...text, identity: { ...text.identity, execution_id: invalid } })
        ).toBe(false);
      expect(useChatPreviewStore.getState().blocks[0]?.text).toBe('临时中文🙂');
      expect(useChatPreviewStore.getState().observation?.identity.execution_id).toBe(executionId);
    }
  );

  it('replaces a null-execution draft only with its matching null-execution canonical block', () => {
    const store = useChatPreviewStore.getState();
    store.arm(previewOwner);
    const begin = previewBegin();
    begin.identity.execution_id = null;
    const text = previewText();
    text.identity.execution_id = null;
    expect(store.accept(begin)).toBe(true);
    expect(store.accept(text)).toBe(true);
    store.canonical(previewCanonical());
    expect(useChatPreviewStore.getState().blocks).toHaveLength(1);
    const canonical = previewCanonical();
    if (canonical.payload.source !== 'agent') throw new Error('missing canonical source');
    canonical.payload.event.execution_id = null;
    store.canonical(canonical);
    expect(useChatPreviewStore.getState().blocks).toEqual([]);
    expect(store.accept(text)).toBe(false);
    expect(store.accept(begin)).toBe(false);
  });

  it('preserves an explicit null canonical identity observed before a delayed Begin', () => {
    const store = useChatPreviewStore.getState();
    store.arm(previewOwner);
    const canonical = previewCanonical();
    if (canonical.payload.source !== 'agent') throw new Error('missing canonical source');
    canonical.payload.event.execution_id = null;
    store.canonical(canonical);
    expect(useChatPreviewStore.getState().executionId).toBeNull();
    expect(store.accept(previewBegin())).toBe(false);
    const begin = previewBegin();
    begin.identity.execution_id = null;
    expect(store.accept(begin)).toBe(true);
    const text = previewText();
    text.identity.execution_id = null;
    expect(store.accept(text)).toBe(false);
  });

  it('also fences a canonical block which arrived before the delayed preview Begin', () => {
    const store = useChatPreviewStore.getState();
    store.arm(previewOwner);
    store.canonical(previewCanonical());
    expect(store.accept(previewBegin())).toBe(true);
    expect(store.accept(previewText())).toBe(false);
  });

  it('does not let a foreign canonical execution replace or close the original draft', () => {
    const store = useChatPreviewStore.getState();
    store.arm(previewOwner);
    store.accept(previewBegin());
    store.accept(previewText());
    const foreign = previewCanonical('final_answer');
    if (foreign.payload.source !== 'agent') throw new Error('missing original canonical agent');
    foreign.payload.event.execution_id = 'other-execution';
    store.canonical(foreign);
    expect(useChatPreviewStore.getState().closed).toBe(false);
    expect(useChatPreviewStore.getState().blocks[0]?.text).toBe('临时中文🙂');
  });

  for (const executionId of [null, 'execution-original'] as const) {
    it.each(['stream_id', 'run_id', 'parent_event_id', 'message_id', 'conversation_id'] as const)(
      `preserves the original draft when canonical has a different inner %s with execution ${executionId}`,
      (field) => {
        const store = useChatPreviewStore.getState();
        store.arm(previewOwner);
        const begin = previewBegin();
        begin.identity.execution_id = executionId;
        const text = previewText();
        text.identity.execution_id = executionId;
        expect(store.accept(begin)).toBe(true);
        expect(store.accept(text)).toBe(true);
        const foreign = previewCanonical();
        if (foreign.payload.source !== 'agent') throw new Error('missing canonical source');
        foreign.payload.event.execution_id = executionId;
        if (field === 'conversation_id') foreign.payload.event.conversation_id = null;
        else foreign.payload.event[field] = 'foreign-inner';
        store.canonical(foreign);
        expect(useChatPreviewStore.getState().closed).toBe(false);
        expect(useChatPreviewStore.getState().blocks[0]?.text).toBe('临时中文🙂');
        expect(useChatPreviewStore.getState().retiredBlocks.size).toBe(0);
      }
    );
  }

  it.each(['stream_id', 'run_id', 'parent_event_id', 'conversation_id'] as const)(
    'binds a canonical-first null-execution witness to its complete tuple before a different Begin: %s',
    (field) => {
      const store = useChatPreviewStore.getState();
      store.arm(previewOwner);
      const canonical = previewCanonical();
      if (canonical.payload.source !== 'agent') throw new Error('missing canonical source');
      canonical.payload.event.execution_id = null;
      store.canonical(canonical);
      const begin = previewBegin();
      begin.identity.execution_id = null;
      const mismatched = {
        ...begin,
        identity: {
          ...begin.identity,
          [field]: field === 'conversation_id' ? null : 'other-inner',
        },
      };
      expect(store.accept(mismatched)).toBe(false);
      expect(useChatPreviewStore.getState().observation).toBeNull();
      expect(store.accept(begin)).toBe(true);
      const text = previewText();
      text.identity.execution_id = null;
      expect(store.accept(text)).toBe(false);
      expect(useChatPreviewStore.getState().boundIdentity).toEqual(begin.identity);
    }
  );

  it.each(['terminal', 'final_answer'] as const)(
    'retires the observation on canonical %s',
    (kind) => {
      const store = useChatPreviewStore.getState();
      store.arm(previewOwner);
      store.accept(previewBegin());
      store.accept(previewText());
      store.canonical(previewCanonical(kind));
      expect(store.accept(previewBegin())).toBe(false);
      expect(store.accept(previewText())).toBe(false);
      expect(useChatPreviewStore.getState().closed).toBe(true);
    }
  );

  it('does not reopen an ended observation from a new UUID; a real same-ID dispatch must arm afresh', () => {
    const store = useChatPreviewStore.getState();
    const first = store.arm(previewOwner);
    store.accept(previewBegin());
    store.accept(previewText());
    store.accept(previewEvent({ kind: 'reset', request: null, reason: 'finished' }));
    const nextBegin = previewEvent(
      { kind: 'begin', request: previewRequest },
      { observation_id: 'new-observation' }
    );
    expect(store.accept(nextBegin)).toBe(false);
    const next = store.arm(previewOwner);
    expect(next).toBeGreaterThan(first);
    expect(store.accept(previewBegin())).toBe(false);
    expect(store.accept(nextBegin)).toBe(true);
    store.close(first);
    expect(useChatPreviewStore.getState().closed).toBe(false);
  });

  it('closes only preview when UTF8 text budgets are exceeded', () => {
    const store = useChatPreviewStore.getState();
    store.arm(previewOwner);
    store.accept(previewBegin());
    const canonical = useChatStore.getState();
    expect(store.accept(previewText('🙂'.repeat(PREVIEW_LIMITS.packetBytes / 4 + 1)))).toBe(false);
    for (let index = 0; index < PREVIEW_LIMITS.textBytes / PREVIEW_LIMITS.packetBytes; index += 1)
      expect(store.accept(previewText('a'.repeat(PREVIEW_LIMITS.packetBytes), String(index)))).toBe(
        true
      );
    expect(store.accept(previewText('over', '16'))).toBe(false);
    expect(useChatPreviewStore.getState().closed).toBe(true);
    expect(useChatStore.getState()).toBe(canonical);
  });

  it('retires a request with a missing preview piece and rejects its late Begin', () => {
    const store = useChatPreviewStore.getState();
    store.arm(previewOwner);
    store.accept(previewBegin());
    expect(store.accept(previewText('one', '0'))).toBe(true);
    expect(store.accept(previewText('three', '2'))).toBe(false);
    expect(useChatPreviewStore.getState().blocks).toEqual([]);
    expect(store.accept(previewBegin())).toBe(false);
    expect(store.accept(previewText('late', '1'))).toBe(false);
  });

  it('bounds active blocks and never retains unknown extra fields from the transport envelope', () => {
    const store = useChatPreviewStore.getState();
    store.arm(previewOwner);
    expect(
      store.accept({
        ...previewBegin(),
        opaque_payload: 'private',
        identity: { ...previewBegin().identity, opaque_payload: 'private' },
      })
    ).toBe(true);
    expect(useChatPreviewStore.getState().observation).not.toHaveProperty('opaque_payload');
    expect(useChatPreviewStore.getState().observation?.identity).not.toHaveProperty(
      'opaque_payload'
    );
    for (let index = 0; index < PREVIEW_LIMITS.blocks; index += 1)
      expect(
        store.accept(
          previewEvent({
            kind: 'text',
            request: previewRequest,
            source_request_id: 'provider',
            block_id: `block-${index}`,
            piece_index: '0',
            delta: '字',
          })
        )
      ).toBe(true);
    expect(
      store.accept(
        previewEvent({
          kind: 'text',
          request: previewRequest,
          source_request_id: 'provider',
          block_id: 'over-block',
          piece_index: '0',
          delta: '超限',
        })
      )
    ).toBe(false);
    expect(useChatPreviewStore.getState().closed).toBe(true);
  });
});
