/// <reference types="node" />
// @vitest-environment jsdom
// Opt-in real-component observations. The input is exported by the Rust
// WorkArrangementStore harness, never an unvalidated oversized setState graph.
import { createHash } from 'node:crypto';
import { appendFileSync, readFileSync } from 'node:fs';
import { Profiler, type ProfilerOnRenderCallback } from 'react';
import { act, cleanup, render, screen } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it } from 'vitest';
import type { TaskRun } from '../../generated';
import type { WorkTodo } from '../../types/ordinaryWork';
import { useTaskRuntimeStore } from '../../stores/taskRuntimeStore';
import { useSubagentRunStore } from '../../stores/subagentRunStore';
import { TaskRuntimePanel, taskTimestamp } from './TaskRuntimePanel';

type Snapshot = { stage: string; run: TaskRun; todos: WorkTodo[] };
type Fixture = {
  schema_version: 2;
  model: 'echo-ordinary-work-v1';
  qualification: string;
  objects: number;
  work_todos: number;
  snapshots: Snapshot[];
  ordinary_invocation_history: number;
  event_history_axis: string;
  update_workload: { single_row: number; batch_rows: number; atomicity: string };
};

const fixturePath = process.env.EKO_PERF_GUI_FIXTURE;
let previousRootClass: string | null;
let previousWidth: PropertyDescriptor | undefined;
let previousHeight: PropertyDescriptor | undefined;

function required(name: string): string {
  const value = process.env[name];
  if (!value?.trim()) throw new Error(`${name} is required`);
  return value;
}

function loadFixture(): Fixture {
  const bytes = readFileSync(required('EKO_PERF_GUI_FIXTURE'));
  expect(createHash('sha256').update(bytes).digest('hex')).toBe(
    required('EKO_PERF_GUI_FIXTURE_SHA256')
  );
  const fixture = JSON.parse(bytes.toString('utf8')) as Fixture;
  expect(fixture.schema_version).toBe(2);
  expect(fixture.model).toBe('echo-ordinary-work-v1');
  expect(fixture.qualification).toBe('WorkArrangementStore.update + original SQLite row CAS');
  expect(fixture).not.toHaveProperty('graph_depth');
  expect(fixture.work_todos).toBe(fixture.objects);
  expect(fixture.ordinary_invocation_history).toBe(0);
  expect(fixture.event_history_axis).toBe('not varied');
  expect(fixture.update_workload).toEqual({
    single_row: 1,
    batch_rows: fixture.objects,
    atomicity: 'one original CAS per Todo',
  });
  expect([1, 10, 50, 100]).toContain(fixture.objects);
  expect(fixture.snapshots.map((snapshot) => snapshot.stage)).toEqual([
    'initial',
    'single-row',
    'batch',
    'run-state',
  ]);
  const original = fixture.snapshots.at(0);
  if (!original) throw new Error('original persisted work snapshot is absent');
  for (const [index, snapshot] of fixture.snapshots.entries()) {
    expect(snapshot).not.toHaveProperty('plan');
    expect(snapshot.run).not.toHaveProperty('plan_id');
    expect(snapshot.run.run_id).toBe(original.run.run_id);
    expect(snapshot.run.goal_revision).toBe(original.run.goal_revision);
    expect(snapshot.run.goal_sha256).toBe(original.run.goal_sha256);
    expect(snapshot.run.status).toBe(index === 3 ? 'running' : 'paused');
    expect(snapshot.todos.length).toBe(fixture.objects);
    expect(new Set(snapshot.todos.map((todo) => todo.todo_id)).size).toBe(fixture.objects);
    for (const [position, todo] of snapshot.todos.entries()) {
      expect(todo).not.toHaveProperty('task_id');
      expect(todo).not.toHaveProperty('owner_agent');
      const seeded = original.todos.at(position);
      if (!seeded) throw new Error('original work row is absent');
      expect(todo.todo_id).toBe(seeded.todo_id);
      expect(todo.owner).toEqual(seeded.owner);
      expect(todo.owner.database_id).not.toBe('');
      expect(todo.owner.scope_generation).toBe(todo.owner.product_data_generation);
      expect(todo.owner.owner_conversation_id).toBe(snapshot.run.conversation_id);
      const expectedRevision =
        index === 0 ? '1' : index === 1 ? (position === 0 ? '2' : '1') : position === 0 ? '3' : '2';
      expect(todo.revision).toBe(expectedRevision);
      expect(todo.owner.owner_run_id).toBe(snapshot.run.run_id);
      expect(todo.owner.scope_id).toBe(snapshot.run.workspace_id);
      expect(todo.revision).toMatch(/^[1-9]\d*$/);
    }
  }
  return fixture;
}

function publish(snapshot: Snapshot): void {
  useTaskRuntimeStore.setState({
    activeRun: snapshot.run,
    todos: snapshot.todos,
    artifacts: [],
    events: [],
    recoveryBlockers: [],
    continuation: null,
    backgroundCells: [],
    pendingToolDetailKeys: [],
    error: null,
  });
}

beforeEach(() => {
  previousRootClass = document.documentElement.getAttribute('class');
  previousWidth = Object.getOwnPropertyDescriptor(window, 'innerWidth');
  previousHeight = Object.getOwnPropertyDescriptor(window, 'innerHeight');
});

afterEach(() => {
  cleanup();
  useTaskRuntimeStore.getState().reset();
  useSubagentRunStore.setState({ runs: {} });
  if (previousRootClass === null) document.documentElement.removeAttribute('class');
  else document.documentElement.setAttribute('class', previousRootClass);
  if (previousWidth) Object.defineProperty(window, 'innerWidth', previousWidth);
  else Reflect.deleteProperty(window, 'innerWidth');
  if (previousHeight) Object.defineProperty(window, 'innerHeight', previousHeight);
  else Reflect.deleteProperty(window, 'innerHeight');
});

describe.runIf(Boolean(fixturePath))('TaskRuntimePanel qualified performance observations', () => {
  for (const operation of ['mount', 'single-row', 'batch', 'run-state'] as const) {
    it(`records ${operation} of a Rust-persisted ordinary work with matching DOM`, () => {
      const fixture = loadFixture();
      const initial = fixture.snapshots.find(
        (snapshot) =>
          snapshot.stage ===
          (operation === 'batch' ? 'single-row' : operation === 'run-state' ? 'batch' : 'initial')
      );
      const updated = fixture.snapshots.find((snapshot) => snapshot.stage === operation);
      if (!initial || (operation !== 'mount' && !updated)) {
        throw new Error('qualified snapshot missing');
      }
      document.documentElement.classList.add('dark');
      Object.defineProperty(window, 'innerWidth', { configurable: true, value: 1400 });
      Object.defineProperty(window, 'innerHeight', { configurable: true, value: 900 });
      for (let ordinal = 0; ordinal < 35; ordinal += 1) {
        cleanup();
        useSubagentRunStore.setState({ runs: {} });
        publish(initial);
        const commits: { phase: string; actualDurationMs: number; baseDurationMs: number }[] = [];
        const onRender: ProfilerOnRenderCallback = (_id, phase, actualDuration, baseDuration) => {
          commits.push({ phase, actualDurationMs: actualDuration, baseDurationMs: baseDuration });
        };
        const element = (
          <Profiler id="TaskRuntimePanel" onRender={onRender}>
            <TaskRuntimePanel />
          </Profiler>
        );
        if (operation !== 'mount') {
          render(element);
          commits.length = 0;
        }
        const started = performance.now();
        if (operation === 'mount') render(element);
        else if (updated) act(() => publish(updated));
        const elapsedMs = performance.now() - started;
        const rendered = operation === 'mount' ? initial : updated;
        if (!rendered) throw new Error('rendered snapshot missing');
        const heading = screen.getByRole('heading', { level: 2, name: rendered.run.goal });
        expect(heading.textContent).toBe(rendered.run.goal);
        if (rendered.run.status === 'paused') {
          expect(screen.getByLabelText<HTMLTextAreaElement>('任务目标').value).toBe(
            rendered.run.goal
          );
        } else {
          expect(screen.queryByLabelText('任务目标')).toBeNull();
        }
        expect(
          screen.getByText(
            `${rendered.run.status === 'running' ? '执行中' : '已暂停'} · 更新于 ${taskTimestamp(rendered.run.updated_at)}`
          )
        ).toBeTruthy();
        for (const todo of rendered.todos) {
          expect(
            screen.getByText(
              `${{ pending: '待处理', in_progress: '进行中', completed: '已勾选完成' }[todo.status]} · ${todo.content}`
            )
          ).toBeTruthy();
        }
        expect(commits.length).toBeGreaterThan(0);
        appendFileSync(
          required('EKO_PERF_SAMPLES'),
          `${JSON.stringify({
            scenario: `gui/TaskRuntimePanel/${operation}`,
            dataset_sha256: required('EKO_PERF_DATASET_SHA256'),
            source_sha256: required('EKO_PERF_SOURCE_SHA256'),
            protocol_sha256: required('EKO_PERF_PROTOCOL_SHA256'),
            environment_id: required('EKO_PERF_ENVIRONMENT_ID'),
            mode: 'jsdom/react-test-development',
            outcome: 'success',
            process_observation_id: required('EKO_PERF_PROCESS_ID'),
            phase: ordinal < 5 ? 'warmup' : 'measurement',
            sample_index: ordinal < 5 ? ordinal : ordinal - 5,
            elapsed_ns: String(Math.round(elapsedMs * 1_000_000)),
            profiler_commits: commits,
            dom_elements: document.querySelectorAll('*').length,
            correctness: {
              ok: true,
              tasks: fixture.objects,
              ordinary_work_revisions: rendered.todos.map((todo) => todo.revision),
            },
            clock: 'performance.now; milliseconds converted to ns, not ns precision',
            viewport: { width: 1400, height: 900 },
            theme: 'dark',
            subagent_history: 0,
            native_layout_paint: 'not_measured',
            cpu_rss_io: 'separate whole-process observation; not per render',
            mock_boundary: 'typed stores receive accepted fixture; no backend/LLM/network/polling',
          })}\n`
        );
      }
    });
  }
});
