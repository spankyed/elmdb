import { afterEach, describe, expect, it } from 'vitest';
import { createEarsEngine, type Schema } from '../src/index.ts';
import { createTemporaryDatabases } from '../src/lmdb/index.ts';

const schema: Schema = {
  types: {
    Item: {
      fields: {
        title: { type: 'string' },
        score: { type: 'integer', optional: true },
        meta: { type: 'any', optional: true },
      },
      indexes: {
        byTitle: { kind: 'value', fields: ['title'] },
        byScore: { kind: 'value', fields: ['score'] },
      },
    },
  },
  relations: {},
};

const temps = createTemporaryDatabases();

afterEach(() => {
  temps.disposeAll();
});

describe('@elmdb/ears hostile JS boundary & close-race stress', () => {
  it('handles hostile Proxy and throwing then-getters returned from transact() cleanly', () => {
    const { database } = temps.open({ schema });
    const engine = createEarsEngine({ database });

    const throwingThenable = {};
    Object.defineProperty(throwingThenable, 'then', {
      get() {
        throw new Error('hostile-then-getter');
      },
    });
    expect(() => engine.transact(() => {
      engine.create('Item', { title: 'should-commit-or-fail-cleanly', score: 1 }, 'i-then');
      return throwingThenable;
    })).toThrow(/hostile-then-getter/);

    const throwingThenProxy = new Proxy({ ok: true }, {
      get(target, prop, receiver) {
        if (prop === 'then') throw new TypeError('proxy-then-boom');
        return Reflect.get(target, prop, receiver);
      },
    });
    expect(() => engine.transact(() => throwingThenProxy)).toThrow(/proxy-then-boom/);

    // Subsequent normal transactions and queries remain healthy.
    engine.transact(() => {
      engine.create('Item', { title: 'healthy', score: 7 }, 'i-ok');
    });
    expect(engine.get('i-ok')?.fields.title).toBe('healthy');
  });

  it('rejects BigInt/Symbol and survives lone UTF-16 surrogates without corrupting engine state', () => {
    const { database } = temps.open({ schema });
    const engine = createEarsEngine({ database });

    engine.create('Item', { title: 'alpha', score: 10 }, 'i1');

    expect(() => engine.query.of('Item').where('meta', (1n << 80n) as unknown as string).all()).toThrow();
    expect(() => engine.query.of('Item').where('meta', Symbol('x') as unknown as string).all()).toThrow();

    // Lone surrogates are strictly rejected with INVALID_ARGUMENT without poisoning subsequent reads.
    expect(() => engine.query.of('Item').where('title', '\uD800').all()).toThrow(/surrogate/i);
    expect(() => engine.query.of('Item').where('title', '\uDFFF').all()).toThrow(/surrogate/i);
    expect(engine.query.of('Item').where('title', 'alpha').all().map((r) => r.id)).toEqual(['i1']);
  });

  it('survives concurrent close() racing active allAsync(), transact(), and live watches', async () => {
    for (let round = 0; round < 4; round += 1) {
      const { database } = temps.open({ schema });
      const engine = createEarsEngine({ database });

      engine.transact(() => {
        for (let i = 0; i < 20; i += 1) {
          engine.create('Item', { title: `item-${i}`, score: i }, `id-${i}`);
        }
      });

      const watch = engine.query.of('Item').where('score', { gte: 0 }).watch(() => {
        // Observe ticks during close race without throwing.
      });

      const asyncOps: Array<Promise<unknown>> = [];
      for (let i = 0; i < 8; i += 1) {
        asyncOps.push(engine.query.of('Item').where('score', { gte: 0 }).allAsync());
      }
      engine.transact(() => {
        engine.create('Item', { title: `race-${round}`, score: 99 }, `race-${round}`);
      });

      database.close();
      watch.stop();

      const settled = await Promise.allSettled(asyncOps);
      for (const s of settled) {
        if (s.status === 'rejected') {
          expect(s.reason).toBeInstanceOf(Error);
        }
      }
      expect(() => engine.get('id-0')).toThrow();
    }
  });

  it('Stack 4: rejects sparse 0xffffffff arrays on setEmbeddings/beforeCommit, depth > 128, and rolls back i-then cleanly', () => {
    const { database } = temps.open({ schema });
    const engine = createEarsEngine({ database });
    engine.create('Item', { title: 'seed', score: 1 }, 'id-seed');

    const sparse4g = new Array<unknown>(0xffffffff);
    expect(() => engine.setEmbeddings('v', 'id-seed', sparse4g as unknown as number[][])).toThrowError(
      expect.objectContaining({ code: 'INVALID_ARGUMENT' }),
    );
    expect(() => engine.setEmbeddings('v', 'id-seed', [sparse4g] as unknown as number[][])).toThrowError(
      expect.objectContaining({ code: 'INVALID_ARGUMENT' }),
    );
    expect(() => engine.beforeCommit(sparse4g as unknown as string[], () => undefined)).toThrowError(
      expect.objectContaining({ code: 'INVALID_ARGUMENT' }),
    );

    let deep135: Record<string, unknown> = { op: 'eq', field: 'title', value: 'x' };
    for (let i = 0; i < 135; i += 1) deep135 = { op: 'not', filter: deep135 };
    expect(() =>
      engine.query.raw({
        source: { kind: 'type', typeName: 'Item' },
        steps: [{ kind: 'filter', expr: deep135 as never }],
        terminal: { kind: 'ids' },
      }),
    ).toThrowError(expect.objectContaining({ code: 'INVALID_ARGUMENT' }));

    expect(() =>
      engine.transact(() => {
        engine.create('Item', { title: 'rollback-me', score: 2 }, 'i-then');
        return {
          get then() {
            throw new Error('hostile .then getter');
          },
        };
      }),
    ).toThrowError(expect.objectContaining({ code: 'INVALID_ARGUMENT' }));
    expect(engine.get('i-then')).toBeNull();
  });
});
