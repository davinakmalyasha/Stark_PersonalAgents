// Minimal Effect runtime shim for the Stark QuickJS plugin host.
// Implements the generator/combinator surface Effect-style plugins use
// (Effect.gen/fn, sync/promise/try/all/forEach, catch/map, context/layers,
// scopes/finalizers, fibers, Deferred, Duration, Option/Either/Result/Exit,
// Stream basics and a pragmatic Schema builder).

if (!Promise.prototype[Symbol.iterator]) {
  Object.defineProperty(Promise.prototype, Symbol.iterator, {
    configurable: true,
    value: function* () {
      return yield this;
    },
  });
}
const brand = Symbol("stark.effect");
const contBrand = Symbol("stark.continuation");

function makeEffect(run) {
  const effect = Object.create(effectProto);
  effect[brand] = true;
  effect._run = run;
  return effect;
}

async function resolveValue(value, ctx) {
  if (value && typeof value === "object") {
    if (value[brand]) return value._run(ctx);
    if (typeof value.then === "function") return await value;
  }
  if (typeof value === "function" && value._tag === "Tag") {
    return getService(ctx, value);
  }
  return value;
}

async function drive(gen, ctx) {
  let input;
  let failure;
  let failed = false;
  for (;;) {
    let step;
    try {
      step = failed ? gen.throw(failure) : gen.next(input);
    } catch (error) {
      throw error;
    }
    if (step.done) return step.value;
    try {
      input = await resolveValue(step.value, ctx);
      failed = false;
      failure = undefined;
    } catch (error) {
      input = undefined;
      failure = error;
      failed = true;
    }
  }
}

function runEffect(effect, ctx) {
  if (effect && effect[brand]) return Promise.resolve().then(() => effect._run(ctx || emptyContext));
  return Promise.resolve(effect);
}

const effectProto = {
  pipe(...fns) {
    return fns.reduce((value, fn) => fn(value), this);
  },
  then(onFulfilled, onRejected) {
    return runEffect(this).then(onFulfilled, onRejected);
  },
  catch(onRejected) {
    return runEffect(this).catch(onRejected);
  },
  finally(onFinally) {
    return runEffect(this).finally(onFinally);
  },
  *[Symbol.iterator]() {
    return yield this;
  },
  [Symbol.asyncIterator]() {
    const self = this;
    return {
      next() {
        return runEffect(self).then((value) => ({ done: true, value }));
      },
    };
  },
};

// ---------------------------------------------------------------------------
// Context / Layers

function makeContext(entries) {
  const map = new Map(entries || []);
  const ctx = {
    _tag: "Context",
    entries: map,
    get(tag) {
      if (map.has(tag)) return map.get(tag);
      if (tag && Object.prototype.hasOwnProperty.call(tag, "defaultValue")) {
        const value = typeof tag.defaultValue === "function" ? tag.defaultValue() : tag.defaultValue;
        map.set(tag, value);
        return value;
      }
      throw new Error("Service not found: " + (tag && tag.id ? tag.id : String(tag)));
    },
    add(tag, value) {
      return makeContext([...map.entries(), [tag, value]]);
    },
  };
  return ctx;
}
const emptyContext = makeContext([]);

function mergeContexts(left, right) {
  if (!left) return right || emptyContext;
  if (!right) return left;
  return makeContext([...left.entries.entries(), ...right.entries.entries()]);
}

function getService(ctx, tag) {
  return (ctx || emptyContext).get(tag);
}

function makeTag(id, options) {
  const tag = function () {};
  tag._tag = "Tag";
  tag.id = id;
  tag.of = (value) => ({ _tag: "TagValue", tag, value });
  if (options && Object.prototype.hasOwnProperty.call(options, "defaultValue")) {
    tag.defaultValue = options.defaultValue;
  }
  return tag;
}

const Context = {
  GenericTag: (id) => makeTag(id),
  Tag: (id) => makeTag(id),
  Reference: (id, options) => makeTag(id, options),
  make: (tag, value) => makeContext([[tag, value]]),
  empty: () => makeContext([]),
  add: (ctx, tag, value) => ctx.add(tag, value),
  get: (ctx, tag) => ctx.get(tag),
  unsafeMap: (ctx) => ctx,
};

function layerOf(value) {
  if (value && value._layer) return value._layer;
  if (value && value._tag === "Context") return value;
  return emptyContext;
}

const Layer = {
  empty: { _layer: emptyContext },
  succeed: (tag, value) => ({ _layer: makeContext([[tag, value]]) }),
  sync: (tag, fn) => ({ _layer: makeContext([[tag, fn()]]) }),
  effect: (tag, effect) => ({ _effectLayer: async (ctx) => makeContext([[tag, await runEffect(effect, ctx)]]) }),
  scoped: (tag, effect) => ({ _effectLayer: async (ctx) => makeContext([[tag, await runEffect(effect, ctx)]]) }),
  mergeAll: (...layers) => ({ _layer: layers.reduce((acc, layer) => mergeContexts(acc, layerOf(layer)), emptyContext) }),
  merge: (a, b) => ({ _layer: mergeContexts(layerOf(a), layerOf(b)) }),
  provide: (layer, provider) => layer,
  provideMerge: (layer, provider) => ({ _layer: mergeContexts(layerOf(layer), layerOf(provider)) }),
  fresh: (layer) => layer,
};

async function resolveLayer(layer, ctx) {
  if (layer && layer._effectLayer) return await layer._effectLayer(ctx);
  return layerOf(layer);
}

// ---------------------------------------------------------------------------
// Scope / finalizers

function currentScope(ctx) {
  if (ctx && ctx._scope) return ctx._scope;
  if (!globalThis.__starkEffectRootScope) {
    globalThis.__starkEffectRootScope = { finalizers: [] };
  }
  return globalThis.__starkEffectRootScope;
}

async function runFinalizers(scope) {
  while (scope.finalizers.length) {
    const finalizer = scope.finalizers.pop();
    try {
      await runEffect(finalizer, scope.context || emptyContext);
    } catch (error) {
      // best effort
    }
  }
}

function withScope(ctx, scope) {
  const child = makeContext(ctx ? [...ctx.entries.entries()] : []);
  child._scope = scope;
  return child;
}

// ---------------------------------------------------------------------------
// Effects

function succeed(value) {
  return makeEffect(async () => value);
}
function fail(error) {
  return makeEffect(async () => {
    throw error;
  });
}
function sync(fn) {
  return makeEffect(async () => fn());
}
function suspend(fn) {
  return makeEffect(async (ctx) => runEffect(fn(), ctx));
}
function promise(fn, onInterrupt) {
  return makeEffect(async () => fn());
}
function tryEffect(options) {
  return makeEffect(async () => {
    try {
      return await options.try();
    } catch (error) {
      if (options.catch && typeof options.catch === "function") throw options.catch(error);
      throw error;
    }
  });
}
function asyncEffect(register) {
  return makeEffect(
    () =>
      new Promise((resolve, reject) => {
        register((effect) => {
          runEffect(effect).then(resolve, reject);
        });
      }),
  );
}
function flatMap(effect, fn) {
  return makeEffect(async (ctx) => runEffect(fn(await runEffect(effect, ctx)), ctx));
}
function map(effect, fn) {
  return makeEffect(async (ctx) => fn(await runEffect(effect, ctx)));
}
function catchAll(effect, fn) {
  return makeEffect(async (ctx) => {
    try {
      return await runEffect(effect, ctx);
    } catch (error) {
      return runEffect(fn(error), ctx);
    }
  });
}
function catchTag(effect, tag, fn) {
  return catchAll(effect, (error) => {
    if (error && (error._tag === tag || error.tag === tag || error.name === tag)) return fn(error);
    throw error;
  });
}
function catchIf(predicate, fn) {
  return (effect) =>
    catchAll(effect, (error) => {
      if (predicate(error)) return fn(error);
      throw error;
    });
}
function all(items, options) {
  if (Array.isArray(items)) {
    return makeEffect(async (ctx) => {
      const out = [];
      for (const item of items) out.push(await runEffect(item, ctx));
      return out;
    });
  }
  if (items && typeof items.then === "function" && items[brand]) return items;
  return makeEffect(async (ctx) => {
    const out = {};
    for (const [key, item] of Object.entries(items || {})) {
      out[key] = await runEffect(item, ctx);
    }
    return out;
  });
}
function forEach(items, fn) {
  return makeEffect(async (ctx) => {
    const out = [];
    for (const item of items || []) out.push(await runEffect(fn(item), ctx));
    return out;
  });
}
function provide(effect, contextOrLayer) {
  return makeEffect(async (ctx) => {
    const layer = contextOrLayer;
    const merged = mergeContexts(ctx, await resolveLayer(layer, ctx));
    return runEffect(effect, merged);
  });
}
function withFiber(effect, ctx, scope) {
  const fiber = {
    _tag: "Fiber",
    _promise: runEffect(effect, ctx),
    _interrupted: false,
    join() {
      return makeEffect(() => this._promise);
    },
    await() {
      return makeEffect(async () => {
        try {
          return { _tag: "Success", value: await this._promise };
        } catch (error) {
          return { _tag: "Failure", cause: error };
        }
      });
    },
    interrupt() {
      return makeEffect(async () => {
        this._interrupted = true;
        return { _tag: "Interrupted" };
      });
    },
    interruptAs() {
      return this.interrupt();
    },
  };
  if (scope) scope.finalizers.push(fiber.interrupt());
  return fiber;
}

function dual(arity, body) {
  return function (...args) {
    if (args.length >= arity) return body(...args);
    return (value) => body(value, ...args);
  };
}

const Effect = {
  gen: (fn) =>
    makeEffect((ctx) => {
      const gen = fn();
      // Allow plugins yielding Effects/functions through yield*.
      return drive(gen, ctx);
    }),
  fn: (name) => {
    if (typeof name === "function") {
      const fn = name;
      return (...args) =>
        makeEffect((ctx) => {
          const result = fn(...args);
          return result && typeof result.next === "function" ? drive(result, ctx) : runEffect(result, ctx);
        });
    }
    return (fn) => (...args) =>
      makeEffect((ctx) => {
        const result = fn(...args);
        return result && typeof result.next === "function" ? drive(result, ctx) : runEffect(result, ctx);
      });
  },
  fnUntraced: (fn) => (...args) =>
    makeEffect((ctx) => {
      const result = fn(...args);
      return result && typeof result.next === "function" ? drive(result, ctx) : runEffect(result, ctx);
    }),
  succeed,
  fail,
  die: (error) => fail(error),
  sync,
  suspend,
  try: tryEffect,
  tryPromise: (options) => tryEffect({ try: options.try, catch: options.catch }),
  promise,
  async: asyncEffect,
  flatMap: dual(2, (effect, fn) => flatMap(effect, fn)),
  map: dual(2, (effect, fn) => map(effect, fn)),
  tap: dual(2, (effect, fn) => flatMap(effect, (value) => map(fn(value), () => value))),
  andThen: dual(2, (effect, next) =>
    flatMap(effect, (value) => (typeof next === "function" ? map(next(value), () => undefined) : next)),
  ),
  zip: dual(2, (left, right) => map(all([left, right]), ([a, b]) => [a, b])),
  zipWith: dual(3, (left, right, fn) => map(all([left, right]), ([a, b]) => fn(a, b))),
  all,
  forEach: dual(2, (items, fn) => forEach(items, fn)),
  catchAll: dual(2, (effect, fn) => catchAll(effect, fn)),
  catchTag: dual(3, (effect, tag, fn) => catchTag(effect, tag, fn)),
  catchIf: dual(3, (effect, predicate, fn) => catchIf(predicate, fn)(effect)),
  catchCause: dual(2, (effect, fn) => catchAll(effect, fn)),
  mapError: dual(2, (effect, fn) =>
    makeEffect(async (ctx) => {
      try {
        return await runEffect(effect, ctx);
      } catch (error) {
        throw fn(error);
      }
    }),
  ),
  orElseSucceed: dual(2, (effect, fn) => catchAll(effect, () => succeed(typeof fn === "function" ? fn() : fn))),
  ignore: (effect) => catchAll(map(effect, () => undefined), () => succeed(undefined)),
  as: dual(2, (effect, value) => map(effect, () => value)),
  asVoid: (effect) => map(effect, () => undefined),
  void: succeed(undefined),
  never: makeEffect(() => new Promise(() => {})),
  sleep: (duration) => makeEffect(() => new Promise((resolve) => setTimeout(resolve, toMillis(duration)))),
  fork: (effect) =>
    makeEffect((ctx) => withFiber(effect, ctx, null)),
  forkScoped: (effect) =>
    makeEffect((ctx) => withFiber(effect, ctx, currentScope(ctx))),
  forkChild: (effect) =>
    makeEffect((ctx) => withFiber(effect, ctx, null)),
  forkDaemon: (effect) =>
    makeEffect((ctx) => withFiber(effect, ctx, null)),
  race: (left, right) => makeEffect(() => Promise.race([runEffect(left), runEffect(right)])),
  timeout: dual(2, (effect, duration) =>
    makeEffect(async (ctx) => {
      const timeout = new Promise((_, reject) => setTimeout(() => reject({ _tag: "TimeoutException" }), toMillis(duration)));
      return Promise.race([runEffect(effect, ctx), timeout]);
    }),
  ),
  timeoutOption: dual(2, (effect, duration) =>
    catchAll(
      map(Effect.timeout(effect, duration), (value) => value),
      () => succeed({ _tag: "None" }),
    ),
  ),
  timeoutOrElse: dual(2, (effect, options) =>
    catchAll(Effect.timeout(effect, options.duration), () => options.orElse()),
  ),
  addFinalizer: (finalizer) =>
    makeEffect((ctx) => {
      currentScope(ctx).finalizers.push(finalizer);
    }),
  scoped: (effect) =>
    makeEffect(async (ctx) => {
      const scope = { finalizers: [], context: ctx };
      try {
        return await runEffect(effect, withScope(ctx, scope));
      } finally {
        await runFinalizers(scope);
      }
    }),
  acquireRelease: (acquire, release) =>
    makeEffect(async (ctx) => {
      const value = await runEffect(acquire, ctx);
      currentScope(ctx).finalizers.push(release(value));
      return value;
    }),
  acquireUseRelease: (acquire, use, release) =>
    makeEffect(async (ctx) => {
      const value = await runEffect(acquire, ctx);
      try {
        return await runEffect(use(value), ctx);
      } finally {
        await runEffect(release(value), ctx);
      }
    }),
  provide: function (...args) {
    if (args.length === 1) {
      const layer = args[0];
      return (effect) => provide(effect, layer);
    }
    return provide(args[0], args[1]);
  },
  provideService: dual(3, (effect, tag, value) =>
    provide(
      effect,
      makeContext([[tag, value]]),
    ),
  ),
  provideContext: dual(2, (effect, ctx) => provide(effect, ctx)),
  context: () => makeEffect((ctx) => ctx || emptyContext),
  service: (tag) => makeEffect((ctx) => getService(ctx || emptyContext, tag)),
  updateService: (tag, fn) =>
    makeEffect((ctx) => {
      const current = getService(ctx || emptyContext, tag);
      return (ctx || emptyContext).add(tag, fn(current));
    }),
  contextWith: (fn) => makeEffect((ctx) => fn(ctx || emptyContext)),
  contextWithEffect: (fn) => makeEffect((ctx) => fn(ctx || emptyContext)),
  result: (effect) =>
    catchAll(
      map(effect, (value) => ({ _tag: "Success", value })),
      (error) => succeed({ _tag: "Failure", error }),
    ),
  exit: (effect) =>
    catchAll(
      map(effect, (value) => ({ _tag: "Success", value })),
      (error) => succeed({ _tag: "Failure", cause: error }),
    ),
  option: (effect) =>
    catchAll(
      map(effect, (value) => ({ _tag: "Some", value })),
      () => succeed({ _tag: "None" }),
    ),
  either: (effect) =>
    catchAll(
      map(effect, (value) => ({ _tag: "Right", right: value })),
      (error) => succeed({ _tag: "Left", left: error }),
    ),
  runPromise: (effect, options) => runEffect(effect, options && options.context),
  runPromiseExit: (effect) =>
    runEffect(effect).then(
      (value) => ({ _tag: "Success", value }),
      (cause) => ({ _tag: "Failure", cause }),
    ),
  runSync: (effect) => {
    let ok = false;
    let value;
    let error;
    runEffect(effect).then(
      (v) => {
        ok = true;
        value = v;
      },
      (e) => {
        error = e;
      },
    );
    if (!ok) throw error || new Error("Effect did not settle synchronously");
    return value;
  },
  runSyncExit: (effect) => {
    let result;
    runEffect(effect).then(
      (value) => (result = { _tag: "Success", value }),
      (cause) => (result = { _tag: "Failure", cause }),
    );
    return result || { _tag: "Failure", cause: new Error("pending") };
  },
  runFork: (effect) => withFiber(effect, emptyContext, null),
  runPromiseExitWith: (effect) => Effect.runPromiseExit(effect),
  imperative: (fn) => makeEffect(async (ctx) => fn()),
  cached: (effect) => {
    let cached;
    return makeEffect((ctx) => {
      if (!cached) cached = runEffect(effect, ctx);
      return cached;
    });
  },
  cachedWithTTL: (effect) => Effect.cached(effect),
  ensuring: dual(2, (effect, finalizer) =>
    makeEffect(async (ctx) => {
      try {
        return await runEffect(effect, ctx);
      } finally {
        await runEffect(finalizer, ctx);
      }
    }),
  ),
  onExit: dual(2, (effect, fn) =>
    makeEffect(async (ctx) => {
      let exit;
      try {
        const value = await runEffect(effect, ctx);
        exit = { _tag: "Success", value };
        return value;
      } catch (error) {
        exit = { _tag: "Failure", cause: error };
        throw error;
      } finally {
        await runEffect(fn(exit), ctx);
      }
    }),
  ),
  onError: dual(2, (effect, fn) =>
    catchAll(effect, (error) => flatMap(fn(error), () => fail(error))),
  ),
  onInterrupt: (effect, fn) => effect,
  retry: dual(2, (effect, schedule) => effect),
  schedule: dual(2, (effect, schedule) => effect),
  repeat: dual(2, (effect, schedule) => effect),
  withSpan: (effect) => effect,
  annotate: () => (effect) => effect,
  annotateLogs: () => (effect) => effect,
  logInfo: (message) => sync(() => {}),
  logDebug: (message) => sync(() => {}),
  logWarning: (message) => sync(() => {}),
  logError: (message) => sync(() => {}),
  yieldNow: () => sync(() => Promise.resolve()),
  interrupt: fail({ _tag: "Interrupt" }),
};

// ---------------------------------------------------------------------------
// Small data libraries

function toMillis(duration) {
  if (typeof duration === "number") return duration;
  if (duration && typeof duration.toMillis === "function") return duration.toMillis();
  if (duration && typeof duration.millis === "function") return duration.millis();
  if (duration && typeof duration.valueOf === "function") {
    const value = duration.valueOf();
    if (typeof value === "number") return value;
  }
  return 0;
}
const Duration = {
  millis: (n) => ({ toMillis: () => n, millis: () => n }),
  seconds: (n) => ({ toMillis: () => n * 1000, millis: () => n * 1000 }),
  minutes: (n) => ({ toMillis: () => n * 60000, millis: () => n * 60000 }),
  zero: { toMillis: () => 0, millis: () => 0 },
  toMillis,
  decode: (value) => ({ _tag: "Right", right: { toMillis: () => toMillis(value) } }),
};

const Option = {
  some: (value) => ({ _tag: "Some", value }),
  none: () => ({ _tag: "None" }),
  isSome: (option) => !!(option && option._tag === "Some"),
  isNone: (option) => !option || option._tag === "None",
  getOrUndefined: (option) => (option && option._tag === "Some" ? option.value : undefined),
  getOrElse: (option, fallback) => (option && option._tag === "Some" ? option.value : typeof fallback === "function" ? fallback() : fallback),
  map: (option, fn) => (option && option._tag === "Some" ? { _tag: "Some", value: fn(option.value) } : { _tag: "None" }),
  flatMap: (option, fn) => (option && option._tag === "Some" ? fn(option.value) : { _tag: "None" }),
  match: (option, handlers) =>
    option && option._tag === "Some" ? handlers.onSome(option.value) : handlers.onNone(),
  matchEffect: (option, handlers) =>
    option && option._tag === "Some" ? handlers.onSome(option.value) : handlers.onNone(),
  fromNullable: (value) => (value === null || value === undefined ? { _tag: "None" } : { _tag: "Some", value }),
  liftThrowable: (fn) => (...args) => {
    try {
      return { _tag: "Some", value: fn(...args) };
    } catch {
      return { _tag: "None" };
    }
  },
};

const Either = {
  right: (value) => ({ _tag: "Right", right: value }),
  left: (value) => ({ _tag: "Left", left: value }),
  isRight: (value) => !!(value && value._tag === "Right"),
  isLeft: (value) => !!(value && value._tag === "Left"),
  match: (value, handlers) =>
    value && value._tag === "Right" ? handlers.onRight(value.right) : handlers.onLeft(value.left),
};

const Result = {
  succeed: (value) => ({ _tag: "Success", success: value, value }),
  fail: (error) => ({ _tag: "Failure", failure: error, error }),
  isSuccess: (value) => !!(value && (value._tag === "Success" || value._tag === "Ok")),
  isFailure: (value) => !!(value && (value._tag === "Failure" || value._tag === "Err")),
  getOrThrow: (value) => {
    if (value && (value._tag === "Success" || value._tag === "Ok")) return value.success !== undefined ? value.success : value.value;
    throw value && (value.failure || value.error);
  },
  try: (options) => {
    try {
      return Result.succeed(options.try());
    } catch (error) {
      return Result.fail(options.catch ? options.catch(error) : error);
    }
  },
};

const Exit = {
  succeed: (value) => ({ _tag: "Success", value }),
  fail: (cause) => ({ _tag: "Failure", cause }),
  failCause: (cause) => ({ _tag: "Failure", cause }),
  isSuccess: (exit) => !!(exit && exit._tag === "Success"),
  isFailure: (exit) => !!(exit && exit._tag === "Failure"),
  hasInterrupts: () => false,
};

const Cause = {
  fail: (error) => error,
  die: (error) => error,
  interrupt: { _tag: "Interrupt" },
  squash: (cause) => cause,
  pretty: (cause) => String(cause),
  isInterruptedOnly: () => false,
};

const Deferred = {
  makeUnsafe: () => {
    let resolve;
    let reject;
    const promise = new Promise((res, rej) => {
      resolve = res;
      reject = rej;
    });
    return {
      _tag: "Deferred",
      done(value) {
        resolve(value);
      },
      doneUnsafe(value) {
        resolve(value);
      },
      fail(error) {
        reject(error);
      },
      failCause(cause) {
        reject(cause);
      },
      await: () => promise,
    };
  },
  make: () => sync(() => Deferred.makeUnsafe()),
  await: (deferred) => makeEffect(() => deferred.await()),
  done: (deferred, value) => sync(() => deferred.done(value)),
  doneUnsafe: (deferred, value) => deferred.doneUnsafe(value),
};

const Fiber = {
  join: (fiber) => fiber.join(),
  interrupt: (fiber) => fiber.interrupt(),
  await: (fiber) => fiber.await(),
};

// Stream: async-iterable backed subset.
function makeStream(source) {
  const stream = {
    _tag: "Stream",
    _source: source,
    [Symbol.asyncIterator]() {
      return source()[Symbol.asyncIterator]();
    },
    pipe(...fns) {
      return fns.reduce((value, fn) => fn(value), stream);
    },
  };
  return stream;
}
const Stream = {
  empty: makeStream(async function* () {}),
  succeed: (value) => makeStream(async function* () { yield value; }),
  fromIterable: (iterable) => makeStream(async function* () { for (const item of iterable) yield item; }),
  fromEffect: (effect) => makeStream(async function* () { yield await runEffect(effect); }),
  fromEffectRepeat: (effect) =>
    makeStream(async function* () {
      for (;;) yield await runEffect(effect);
    }),
  make: (fn) => makeStream(async function* () { yield* fn(); }),
  unwrap: (effect) => makeStream(async function* () {
    const inner = await runEffect(effect);
    yield* inner;
  }),
  map: (stream, fn) => makeStream(async function* () {
    for await (const item of stream) yield fn(item);
  }),
  tap: (stream, fn) => makeStream(async function* () {
    for await (const item of stream) {
      await runEffect(fn(item));
      yield item;
    }
  }),
  filter: (stream, pred) => makeStream(async function* () {
    for await (const item of stream) if (pred(item)) yield item;
  }),
  filterMap: (stream, fn) => makeStream(async function* () {
    for await (const item of stream) {
      const mapped = fn(item);
      if (mapped && mapped._tag === "Some") yield mapped.value;
    }
  }),
  take: (stream, n) => makeStream(async function* () {
    let count = 0;
    if (count >= n) return;
    for await (const item of stream) {
      if (count >= n) return;
      yield item;
      count += 1;
    }
  }),
  runForEach: (stream, fn) =>
    makeEffect(async () => {
      for await (const item of stream) await runEffect(fn(item));
    }),
  runCollect: (stream) =>
    makeEffect(async () => {
      const out = [];
      for await (const item of stream) out.push(item);
      return out;
    }),
  runDrain: (stream) =>
    makeEffect(async () => {
      for await (const _item of stream) {
        // drain
      }
    }),
  catchAll: (stream, fn) =>
    makeStream(async function* () {
      try {
        yield* stream;
      } catch (error) {
        const recovered = await runEffect(fn(error));
        if (recovered) yield* recovered;
      }
    }),
  catchCause: (stream, fn) => stream,
  concat: (left, right) =>
    makeStream(async function* () {
      yield* left;
      yield* right;
    }),
  orDie: (stream) => stream,
  run: (stream, sink) => Stream.runDrain(stream),
};

const Scope = {
  make: () => sync(() => ({ finalizers: [], addFinalizer: (effect) => ({ finalizers: [] }) })),
  addFinalizer: (finalizer) => Effect.addFinalizer(finalizer),
  extend: (scope, effect) => effect,
  close: (scope, exit) => sync(() => undefined),
};

const Semaphore = {
  make: (permits) => sync(() => {
    let available = permits;
    const waiters = [];
    const acquire = () =>
      makeEffect(() => new Promise((resolve) => {
        if (available > 0) {
          available -= 1;
          resolve(undefined);
        } else {
          waiters.push(() => {
            available -= 1;
            resolve(undefined);
          });
        }
      }));
    return {
      withPermits: (n) => (effect) =>
        makeEffect(async (ctx) => {
          await runEffect(acquire());
          try {
            return await runEffect(effect, ctx);
          } finally {
            available += 1;
            const next = waiters.shift();
            if (next) next();
          }
        }),
      withPermit: (effect) => makeEffect(async (ctx) => {
        await runEffect(acquire());
        try {
          return await runEffect(effect, ctx);
        } finally {
          available += 1;
          const next = waiters.shift();
          if (next) next();
        }
      }),
    };
  }),
  makeUnsafe: (permits) => {
    let available = permits;
    const waiters = [];
    return {
      withPermits: (n) => (effect) =>
        makeEffect(async (ctx) => {
          if (available < n) await new Promise((res) => waiters.push(res));
          available -= n;
          try {
            return await runEffect(effect, ctx);
          } finally {
            available += n;
            while (waiters.length && available > 0) {
              available -= 1;
              waiters.shift()();
            }
          }
        }),
      withPermit: (effect) => makeEffect(async (ctx) => runEffect(effect, ctx)),
    };
  },
};

const Ref = {
  make: (value) => sync(() => {
    let current = value;
    return {
      get: sync(() => current),
      set: (next) => sync(() => { current = next; }),
      update: (fn) => sync(() => { current = fn(current); }),
      modify: (fn) => sync(() => { const res = fn(current); current = res.value !== undefined ? res.value : current; return res; }),
    };
  }),
  unsafeMake: (value) => {
    let current = value;
    return {
      get: sync(() => current),
      set: (next) => sync(() => { current = next; }),
      update: (fn) => sync(() => { current = fn(current); }),
    };
  },
};

const Queue = {
  unbounded: () => sync(() => {
    const items = [];
    const waiters = [];
    let ended = false;
    return {
      offer: (value) => sync(() => {
        items.push(value);
        const waiter = waiters.shift();
        if (waiter) waiter({ value, done: false });
      }),
      offerUnsafe: (value) => {
        items.push(value);
        const waiter = waiters.shift();
        if (waiter) waiter({ value, done: false });
      },
      take: makeEffect(() => new Promise((resolve) => {
        if (items.length) resolve(items.shift());
        else if (ended) resolve({ _tag: "Done" });
        else waiters.push(resolve);
      })),
      shutdown: sync(() => { ended = true; while (waiters.length) waiters.shift()({ done: true }); }),
      shutdownUnsafe: () => { ended = true; while (waiters.length) waiters.shift()({ done: true }); },
      sizeUnsafe: () => items.length,
    };
  }),
  dropping: () => Queue.unbounded(),
};

const RefArray = {};

// ---------------------------------------------------------------------------
// Schema (pragmatic builder used by plugin definitions)

function makeSchema(kind, config) {
  const schema = {
    _tag: "Schema",
    _kind: kind,
    _config: config || {},
    pipe(...fns) {
      return fns.reduce((value, fn) => (typeof fn === "function" ? fn(value) : value), schema);
    },
    annotations() {
      return schema;
    },
    annotate() {
      return schema;
    },
    check() {
      return schema;
    },
    make(value) {
      return value;
    },
    fields: config && config.fields ? config.fields : undefined,
    decode: (value) => decodeSchema(schema, value),
    encode: (value) => value,
  };
  return schema;
}

function decodeSchema(schema, value) {
  if (typeof schema === "function") return schema(value);
  if (!schema || !schema._kind) return value;
  switch (schema._kind) {
    case "unknown":
      return value;
    case "string":
      if (typeof value !== "string") throw new Error("Expected string");
      return value;
    case "number":
      if (typeof value !== "number") throw new Error("Expected number");
      return value;
    case "int":
      if (!Number.isInteger(value)) throw new Error("Expected integer");
      return value;
    case "boolean":
      if (typeof value !== "boolean") throw new Error("Expected boolean");
      return value;
    case "literal":
      if (value !== schema._config.value) throw new Error("Expected literal");
      return value;
    case "literals":
      if (!schema._config.values.includes(value)) throw new Error("Expected literal union");
      return value;
    case "array":
      if (!Array.isArray(value)) throw new Error("Expected array");
      return value.map((item) => decodeSchema(schema._config.item, item));
    case "struct": {
      if (!value || typeof value !== "object") throw new Error("Expected object");
      const out = {};
      for (const [key, field] of Object.entries(schema._config.fields)) {
        if (value[key] !== undefined) {
          out[key] = decodeSchema(field, value[key]);
        } else if (field._config && field._config.optional) {
          // omitted
        } else if (field._config && field._config.defaultValue !== undefined) {
          out[key] = field._config.defaultValue;
        }
      }
      return out;
    }
    case "union": {
      let lastError;
      for (const option of schema._config.options) {
        try {
          return decodeSchema(option, value);
        } catch (error) {
          lastError = error;
        }
      }
      throw lastError || new Error("Invalid union");
    }
    case "optional":
      return value === undefined || value === null ? value : decodeSchema(schema._config.item, value);
    case "json":
      return typeof value === "string" ? JSON.parse(value) : value;
    default:
      return value;
  }
}

function schemaField(options) {
  return makeSchema("field", options || {});
}

const Schema = {
  String: makeSchema("string"),
  Number: makeSchema("number"),
  Int: makeSchema("int"),
  Finite: makeSchema("number"),
  Boolean: makeSchema("boolean"),
  Unknown: makeSchema("unknown"),
  Any: makeSchema("unknown"),
  Json: makeSchema("unknown"),
  Void: makeSchema("unknown"),
  Null: makeSchema("literal", { value: null }),
  NullOr: (item) => makeSchema("union", { options: [item, makeSchema("literal", { value: null })] }),
  Literal: (value) => makeSchema("literal", { value }),
  Literals: (values) => makeSchema("literals", { values }),
  Union: (...options) => makeSchema("union", { options: Array.isArray(options[0]) ? options[0] : options }),
  Struct: (fields) => makeSchema("struct", { fields }),
  Array: (item) => makeSchema("array", { item }),
  Tuple: (items) => makeSchema("array", { item: makeSchema("unknown") }),
  Record: (options) => makeSchema("unknown"),
  optional: (item) => makeSchema("field", { item, optional: true }),
  optionalKey: (item) => makeSchema("field", { item, optional: true }),
  withDefault: (item, defaultValue) => makeSchema("field", { item, optional: true, defaultValue }),
  field: schemaField,
  NullishOr: (item) => makeSchema("union", { options: [item, makeSchema("literal", { value: null }), makeSchema("literal", { value: undefined })] }),
  fromJsonString: (item) => makeSchema("json", { item }),
  parseJson: (item) => makeSchema("json", { item }),
  is: (schema) => (value) => {
    try {
      decodeSchema(schema, value);
      return true;
    } catch {
      return false;
    }
  },
  decodeUnknownSync: (schema) => (value) => decodeSchema(schema, value),
  decodeUnknownOption: (schema) => (value) => {
    try {
      return { _tag: "Some", value: decodeSchema(schema, value) };
    } catch {
      return { _tag: "None" };
    }
  },
  decodeUnknownEffect: (schema) => (value) => {
    try {
      return succeed(decodeSchema(schema, value));
    } catch (error) {
      return fail(error);
    }
  },
  decodeUnknown: (schema) => (value) => {
    try {
      return { _tag: "Some", value: decodeSchema(schema, value) };
    } catch {
      return { _tag: "None" };
    }
  },
  decodeSync: (schema) => (value) => decodeSchema(schema, value),
  decodeEffect: (schema) => (value) => succeed(decodeSchema(schema, value)),
  decode: (schema) => (value) => succeed(decodeSchema(schema, value)),
  encodeSync: () => (value) => value,
  encodeEffect: () => (value) => succeed(value),
  encode: () => (value) => succeed(value),
  toTaggedUnion: () => (schema) => schema,
  TaggedError: (tag) =>
    class TaggedError extends Error {
      constructor(fields) {
        super((fields && fields.message) || tag);
        Object.assign(this, fields || {});
        this._tag = tag;
      }
    },
  TaggedStruct: (tag, fields) => makeSchema("struct", { fields: { _tag: makeSchema("literal", { value: tag }), ...(fields || {}) } }),
  fromJsonString2: (item) => item,
};
Schema.Schema = { Type: null };

const SchemaAST = {};

// ---------------------------------------------------------------------------
// Misc exports

const ExitCodes = {};
const Clock = {
  currentTimeMillisUnsafe: () => Date.now(),
  currentTimeMillis: sync(() => Date.now()),
  sleep: Effect.sleep,
};

const StreamHelpers = {};

const root = {
  Effect,
  Context,
  Layer,
  Schema,
  SchemaAST,
  Stream,
  Scope,
  Cause,
  Deferred,
  Duration,
  Option,
  Either,
  Result,
  Exit,
  Fiber,
  Semaphore,
  Ref,
  Queue,
  Clock,
  random: () => Math.random(),
};
root.default = root;
export default root;
export {
  Effect,
  Context,
  Layer,
  Schema,
  SchemaAST,
  Stream,
  Scope,
  Cause,
  Deferred,
  Duration,
  Option,
  Either,
  Result,
  Exit,
  Fiber,
  Semaphore,
  Ref,
  Queue,
  Clock,
};

globalThis.__starkRunEffect = (effect, ctx) => runEffect(effect, ctx || emptyContext);
globalThis.__starkRunMaybeEffect = (value, ctx) => {
  if (value && typeof value === "object" && typeof value[Symbol.iterator] === "function" && !value.then && !value[brand]) {
    return drive(value, ctx || emptyContext);
  }
  return runEffect(value, ctx || emptyContext);
};
globalThis.__starkDisposeEffects = () => {
  const scope = globalThis.__starkEffectRootScope;
  if (!scope) return Promise.resolve();
  return runFinalizers(scope);
};
