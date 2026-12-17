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
const causeBrand = Symbol("stark.cause");
const FiberTokenTagPlaceholder = null;

function wrapCause(kind, error) {
  return { [causeBrand]: true, kind, error };
}
function isWrappedCause(value) {
  return !!(value && typeof value === "object" && value[causeBrand]);
}
function isCauseObject(value) {
  return !!(
    value &&
    typeof value === "object" &&
    (value._tag === "Fail" ||
      value._tag === "Die" ||
      value._tag === "Interrupt" ||
      value._tag === "Empty" ||
      value._tag === "Sequential" ||
      value._tag === "Parallel")
  );
}
function causeObjectFromWrapped(wrapped) {
  if (wrapped.kind === "fail") return { _tag: "Fail", error: wrapped.error };
  if (wrapped.kind === "die") return { _tag: "Die", defect: wrapped.error };
  if (wrapped.kind === "interrupt") {
    const input = wrapped.error;
    return {
      _tag: "Interrupt",
      ...(input && typeof input === "object" && "fiberId" in input ? { fiberId: input.fiberId } : {}),
    };
  }
  if (wrapped.kind === "sequential" || wrapped.kind === "parallel") {
    return {
      _tag: wrapped.kind === "sequential" ? "Sequential" : "Parallel",
      reasons: wrapped.error,
    };
  }
  return { _tag: "Die", defect: wrapped.error };
}
function wrappedFromCauseObject(cause) {
  switch (cause._tag) {
    case "Fail":
      return wrapCause("fail", cause.error);
    case "Die":
      return wrapCause("die", cause.defect);
    case "Interrupt":
      return wrapCause("interrupt", cause);
    case "Empty":
      return wrapCause("die", cause);
    case "Sequential":
      return wrapCause("sequential", (cause.reasons || []).map(normalizeCause));
    case "Parallel":
      return wrapCause("parallel", (cause.reasons || []).map(normalizeCause));
    default:
      return wrapCause("die", cause);
  }
}
function normalizeCause(cause) {
  if (isWrappedCause(cause)) return causeObjectFromWrapped(cause);
  if (isCauseObject(cause)) return cause;
  return { _tag: "Fail", error: cause };
}
function asWrappedCause(thrown) {
  if (isWrappedCause(thrown)) return thrown;
  if (isCauseObject(thrown)) return wrappedFromCauseObject(thrown);
  return wrapCause("die", thrown);
}
function asWrappedFailure(thrown) {
  if (isWrappedCause(thrown)) return thrown;
  if (isCauseObject(thrown)) return wrappedFromCauseObject(thrown);
  return wrapCause("fail", thrown);
}
function throwWrapped(wrapped) {
  throw wrapped;
}
function failureExit(wrapped) {
  return { _tag: "Failure", cause: causeObjectFromWrapped(asWrappedCause(wrapped)) };
}
function successExit(value) {
  return { _tag: "Success", value };
}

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
    try {
      return getService(ctx, value);
    } catch (error) {
      throw wrapCause("die", error);
    }
  }
  return value;
}

function interruptTokenOf(ctx) {
  if (!ctx || typeof FiberTokenTag === "undefined") return null;
  try {
    const found = lookupService(ctx, FiberTokenTag);
    return found.found ? found.value : null;
  } catch {
    return null;
  }
}
function throwIfInterrupted(ctx) {
  const token = interruptTokenOf(ctx);
  if (token && token.interrupted) throw wrapCause("interrupt", { _tag: "Interrupt" });
}

async function drive(gen, ctx) {
  let input;
  let failure;
  let failedKind = null;
  let failInto;
  let started = false;
  for (;;) {
    if (started) throwIfInterrupted(ctx);
    let step;
    try {
      step = failedKind ? gen.throw(failure) : gen.next(input);
    } catch (error) {
      started = true;
      if (isWrappedCause(error)) throw error;
      if (failedKind === "fail" && error === failInto) {
        throw wrapCause("fail", error);
      }
      throw wrapCause("die", error);
    }
    started = true;
    if (step.done) return step.value;
    try {
      input = await resolveValue(step.value, ctx);
      failedKind = null;
      failure = undefined;
      failInto = undefined;
    } catch (error) {
      const wrapped = asWrappedFailure(error);
      if (wrapped.kind !== "fail") throw wrapped;
      input = undefined;
      failure = wrapped.error;
      failInto = wrapped.error;
      failedKind = "fail";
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
// Context / Layers / Scope

function unwrapTagValue(value) {
  if (value && value._tag === "TagValue" && Object.prototype.hasOwnProperty.call(value, "value")) {
    return value.value;
  }
  return value;
}

function makeContext(entries) {
  const map = new Map(entries || []);
  const ctx = {
    _tag: "Context",
    entries: map,
    has(tag) {
      return map.has(tag) || !!(tag && Object.prototype.hasOwnProperty.call(tag, "defaultValue"));
    },
    get(tag) {
      if (map.has(tag)) return unwrapTagValue(map.get(tag));
      if (tag === ScopeTag) return rootScope();
      if (tag && Object.prototype.hasOwnProperty.call(tag, "defaultValue")) {
        const value = typeof tag.defaultValue === "function" ? tag.defaultValue() : tag.defaultValue;
        map.set(tag, value);
        return unwrapTagValue(value);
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

function lookupService(ctx, tag) {
  const target = ctx || emptyContext;
  if (target.entries && target.entries.has(tag)) {
    return { found: true, value: unwrapTagValue(target.entries.get(tag)) };
  }
  if (tag === ScopeTag) return { found: true, value: rootScope() };
  if (tag && Object.prototype.hasOwnProperty.call(tag, "defaultValue")) {
    return {
      found: true,
      value: unwrapTagValue(
        typeof tag.defaultValue === "function" ? tag.defaultValue() : tag.defaultValue,
      ),
    };
  }
  return { found: false, value: undefined };
}

function getService(ctx, tag) {
  const result = lookupService(ctx, tag);
  if (result.found) return result.value;
  throw new Error("Service not found: " + (tag && tag.id ? tag.id : String(tag)));
}

function makeTag(id, options) {
  const tag = function () {};
  tag._tag = "Tag";
  tag.id = id;
  tag.key = id;
  tag.of = (value) => ({ _tag: "TagValue", tag, value });
  if (options && Object.prototype.hasOwnProperty.call(options, "defaultValue")) {
    tag.defaultValue = options.defaultValue;
  }
  tag[Symbol.iterator] = function* () {
    return yield this;
  };
  return tag;
}

function makeServiceClass(id) {
  class Service {
    constructor() {}
    static of(value) {
      return { _tag: "TagValue", tag: Service, value };
    }
  }
  Service._tag = "Tag";
  Service.id = id;
  Service.key = id;
  Service[Symbol.iterator] = function* () {
    return yield this;
  };
  return Service;
}

const Context = {
  GenericTag: (id) => makeTag(id),
  Tag: (id) => makeTag(id),
  Service: function (...args) {
    if (args.length === 0) return (id) => makeServiceClass(id);
    return makeServiceClass(args[0]);
  },
  Reference: (id, options) => makeTag(id, options),
  make: (tag, value) => makeContext([[tag, value]]),
  empty: () => makeContext([]),
  add: (ctx, tag, value) => (ctx || emptyContext).add(tag, value),
  get: (ctx, tag) => getService(ctx, tag),
  pick: (...tags) => (ctx) => {
    const flat = tags.flat();
    const entries = [];
    for (const tag of flat) {
      const found = lookupService(ctx, tag);
      if (found.found) entries.push([tag, found.value]);
    }
    return makeContext(entries);
  },
  unsafeMap: (ctx) => ctx,
};

function layerOf(value) {
  if (!value) return emptyContext;
  if (value._tag === "Context") return value;
  if (value._layer) return value._layer;
  return value;
}

function makeLayer(resolve) {
  return { _tag: "Layer", _resolve: resolve };
}

async function resolveLayer(layer, ctx) {
  const context = ctx || emptyContext;
  if (layer && typeof layer._resolve === "function") return await layer._resolve(context);
  if (layer && typeof layer._effectLayer === "function") {
    return await layer._effectLayer(context);
  }
  return layerOf(layer);
}

const Layer = {
  empty: makeLayer(async () => emptyContext),
  succeed: (tag, value) => makeLayer(async () => makeContext([[tag, value]])),
  sync: (tag, fn) => makeLayer(async () => makeContext([[tag, fn()]])),
  effect: (tag, effect) =>
    makeLayer(async (ctx) => makeContext([[tag, await runEffect(effect, ctx)]])),
  scoped: (tag, effect) =>
    makeLayer(async (ctx) => makeContext([[tag, await runEffect(effect, ctx)]])),
  effectDiscard: (effect) =>
    makeLayer(async (ctx) => {
      await runEffect(effect, ctx);
      return emptyContext;
    }),
  fromEffect: (effect) =>
    makeLayer(async (ctx) => {
      await runEffect(effect, ctx);
      return emptyContext;
    }),
  succeedContext: (context) => makeLayer(async () => context),
  mergeAll: (...layers) =>
    makeLayer(async (ctx) => {
      let acc = emptyContext;
      for (const layer of layers.flat()) {
        acc = mergeContexts(acc, await resolveLayer(layer, ctx));
      }
      return acc;
    }),
  merge: (a, b) =>
    makeLayer(async (ctx) =>
      mergeContexts(await resolveLayer(a, ctx), await resolveLayer(b, ctx)),
    ),
  provide: (layer, provider) =>
    makeLayer(async (ctx) => {
      const provided = await resolveLayer(provider, ctx);
      return resolveLayer(layer, mergeContexts(ctx, provided));
    }),
  provideMerge: (layer, provider) =>
    makeLayer(async (ctx) => {
      const provided = await resolveLayer(provider, ctx);
      const built = await resolveLayer(layer, mergeContexts(ctx, provided));
      return mergeContexts(built, provided);
    }),
  fresh: (layer) => layer,
  build: (layer) => makeEffect((ctx) => resolveLayer(layer, ctx)),
  buildWithScope: (scope, layer) =>
    makeEffect((ctx) => resolveLayer(layer, withScope(ctx, scope))),
  flatMap: (layer, fn) =>
    makeLayer(async (ctx) => {
      const built = await resolveLayer(layer, ctx);
      const next = await resolveLayer(fn(built), mergeContexts(ctx, built));
      return mergeContexts(built, next);
    }),
  map: (layer, fn) => makeLayer(async (ctx) => fn(await resolveLayer(layer, ctx))),
  unwrapEffect: (effect) =>
    makeLayer(async (ctx) => resolveLayer(await runEffect(effect, ctx), ctx)),
};

// Scope / finalizers

const ScopeTag = makeTag("effect/Scope");
const FiberTokenTag = makeTag("stark/FiberInterruptToken");

function makeScope(parent) {
  const scope = {
    _tag: "Scope",
    _id: Math.random().toString(36).slice(2),
    finalizers: [],
    closed: false,
    parent: parent || null,
    context: null,
    addFinalizer(finalizer) {
      if (scope.closed) return false;
      scope.finalizers.push(finalizer);
      return true;
    },
  };
  return scope;
}

function rootScope() {
  if (!globalThis.__starkEffectRootScope) {
    globalThis.__starkEffectRootScope = makeScope();
  }
  return globalThis.__starkEffectRootScope;
}

function currentScope(ctx) {
  if (ctx) {
    if (ctx.entries && ctx.entries.has(ScopeTag)) return ctx.entries.get(ScopeTag);
    if (ctx._scope) return ctx._scope;
  }
  return rootScope();
}

function withScope(ctx, scope) {
  const base = ctx || emptyContext;
  const child = makeContext([...base.entries.entries(), [ScopeTag, scope]]);
  child._scope = scope;
  if (!scope.context) scope.context = child;
  return child;
}

async function runFinalizer(finalizer, context, exit) {
  try {
    let value = finalizer;
    if (typeof finalizer === "function") value = finalizer(exit || { _tag: "Success", value: undefined });
    await runEffect(value, context || emptyContext);
  } catch (error) {
    // finalizers are best effort
  }
}

async function runFinalizers(scope, exit) {
  if (!scope || scope.closed) return;
  scope.closed = true;
  while (scope.finalizers.length) {
    const finalizer = scope.finalizers.pop();
    await runFinalizer(finalizer, scope.context, exit);
  }
}

const Scope = {
  Scope: ScopeTag,
  Closeable: ScopeTag,
  make: () => sync(() => makeScope()),
  addFinalizer: (scope, finalizer) =>
    makeEffect(() => {
      const target = scope || currentScope(emptyContext);
      if (target.closed) return;
      target.finalizers.push(
        typeof finalizer === "function" ? finalizer : () => finalizer,
      );
    }),
  close: (scope, exit) =>
    makeEffect(() => runFinalizers(scope, exit || { _tag: "Success", value: undefined })),
  fork: (parent) =>
    sync(() => {
      const base = parent || rootScope();
      const child = makeScope(base);
      base.finalizers.push((exit) => runFinalizers(child, exit));
      return child;
    }),
  provide: function (...args) {
    const apply = (scope, effect) =>
      makeEffect((ctx) => runEffect(effect, withScope(ctx, scope)));
    if (args.length === 1) {
      const scope = args[0];
      return (effect) => apply(scope, effect);
    }
    return apply(args[0], args[1]);
  },
  extend: (scope, effect) =>
    makeEffect((ctx) => runEffect(effect, withScope(ctx, scope))),
};

// ---------------------------------------------------------------------------
// Effects

function later(fn, ms) {
  if (typeof setTimeout === "function") return setTimeout(fn, ms);
  Promise.resolve().then(fn);
  return 0;
}

function clearTimer(id) {
  if (typeof clearTimeout === "function") clearTimeout(id);
}

function sleepMillis(ms) {
  return new Promise((resolve) => later(resolve, ms));
}

function isEffect(value) {
  return !!(value && typeof value === "object" && value[brand]);
}

function succeed(value) {
  return makeEffect(async () => value);
}
function fail(error) {
  return makeEffect(async () => {
    throw wrapCause("fail", error);
  });
}
function die(error) {
  return makeEffect(async () => {
    throw wrapCause("die", error);
  });
}
function sync(fn) {
  return makeEffect(async () => {
    try {
      return fn();
    } catch (error) {
      if (isWrappedCause(error)) throw error;
      throw wrapCause("die", error);
    }
  });
}
function suspend(fn) {
  return makeEffect(async (ctx) => {
    let next;
    try {
      next = fn();
    } catch (error) {
      if (isWrappedCause(error)) throw error;
      throw wrapCause("die", error);
    }
    return runEffect(next, ctx);
  });
}
function promise(fn, _onInterrupt) {
  return makeEffect(async () => {
    try {
      return await fn();
    } catch (error) {
      if (isWrappedCause(error)) throw error;
      throw wrapCause("die", error);
    }
  });
}
function tryEffect(options) {
  return makeEffect(async () => {
    try {
      return await options.try();
    } catch (error) {
      if (isWrappedCause(error)) throw error;
      if (options.catch && typeof options.catch === "function") {
        let mapped;
        try {
          mapped = options.catch(error);
        } catch (mappedError) {
          if (isWrappedCause(mappedError)) throw mappedError;
          throw wrapCause("die", mappedError);
        }
        throw wrapCause("fail", mapped);
      }
      throw wrapCause("fail", error);
    }
  });
}
function tryPromiseEffect(options) {
  const controller = typeof AbortController === "function" ? new AbortController() : null;
  return makeEffect(async () => {
    try {
      return await options.try(controller ? controller.signal : undefined);
    } catch (error) {
      if (isWrappedCause(error)) throw error;
      if (options.catch && typeof options.catch === "function") {
        let mapped;
        try {
          mapped = options.catch(error);
        } catch (mappedError) {
          if (isWrappedCause(mappedError)) throw mappedError;
          throw wrapCause("die", mappedError);
        }
        throw wrapCause("fail", mapped);
      }
      throw wrapCause("fail", error);
    }
  });
}
function asyncEffect(register) {
  return makeEffect(
    () =>
      new Promise((resolve, reject) => {
        let settled = false;
        const resume = (value) => {
          if (settled) return;
          settled = true;
          if (isEffect(value) || (value && typeof value.then === "function")) {
            runEffect(value, emptyContext).then(resolve, reject);
          } else {
            resolve(value);
          }
        };
        try {
          register(resume);
        } catch (error) {
          settled = true;
          reject(isWrappedCause(error) ? error : wrapCause("die", error));
        }
      }),
  );
}
function callback(register) {
  return makeEffect(
    (ctx) =>
      new Promise((resolve, reject) => {
        let settled = false;
        let cleanupValue;
        const runCleanup = () => {
          try {
            if (cleanupValue) {
              const cleanup = runEffect(cleanupValue, ctx);
              if (cleanup && typeof cleanup.catch === "function") cleanup.catch(() => {});
            }
          } catch {
            // ignore cleanup failures
          }
        };
        const resume = (effect) => {
          if (settled) return;
          settled = true;
          runCleanup();
          runEffect(effect, ctx).then(resolve, reject);
        };
        try {
          cleanupValue = register(resume);
          if (settled) runCleanup();
        } catch (error) {
          if (!settled) {
            settled = true;
            reject(isWrappedCause(error) ? error : wrapCause("die", error));
          }
        }
      }),
  );
}
function flatMap(effect, fn) {
  return makeEffect(async (ctx) => {
    const value = await runEffect(effect, ctx);
    throwIfInterrupted(ctx);
    let next;
    try {
      next = fn(value);
    } catch (error) {
      if (isWrappedCause(error)) throw error;
      throw wrapCause("die", error);
    }
    return runEffect(next, ctx);
  });
}
function map(effect, fn) {
  return makeEffect(async (ctx) => {
    const value = await runEffect(effect, ctx);
    throwIfInterrupted(ctx);
    try {
      return fn(value);
    } catch (error) {
      if (isWrappedCause(error)) throw error;
      throw wrapCause("die", error);
    }
  });
}
function catchAll(effect, fn) {
  return makeEffect(async (ctx) => {
    try {
      return await runEffect(effect, ctx);
    } catch (error) {
      const wrapped = asWrappedCause(error);
      if (wrapped.kind !== "fail") throw wrapped;
      let next;
      try {
        next = fn(wrapped.error);
      } catch (handlerError) {
        if (isWrappedCause(handlerError)) throw handlerError;
        throw wrapCause("die", handlerError);
      }
      return runEffect(next, ctx);
    }
  });
}
function catchCause(effect, fn) {
  return makeEffect(async (ctx) => {
    try {
      return await runEffect(effect, ctx);
    } catch (error) {
      const cause = causeObjectFromWrapped(asWrappedCause(error));
      let next;
      try {
        next = fn(cause);
      } catch (handlerError) {
        if (isWrappedCause(handlerError)) throw handlerError;
        throw wrapCause("die", handlerError);
      }
      return runEffect(next, ctx);
    }
  });
}
function catchTag(effect, tag, fn) {
  return catchAll(effect, (error) => {
    if (error && (error._tag === tag || error.tag === tag || error.name === tag || error.type === tag)) {
      return fn(error);
    }
    throw error;
  });
}
function catchTags(effect, handlers) {
  return catchAll(effect, (error) => {
    const tag = error && (error._tag || error.tag || error.name || error.type);
    if (tag && handlers && typeof handlers[tag] === "function") return handlers[tag](error);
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
function catchCauseIf(effect, predicate, fn) {
  return catchCause(effect, (cause) => {
    let matches;
    try {
      matches = predicate(cause);
    } catch (error) {
      if (isWrappedCause(error)) throw error;
      throw wrapCause("die", error);
    }
    if (matches) return fn(cause);
    throw wrappedFromCauseObject(cause);
  });
}
function all(items, options) {
  if (Array.isArray(items)) {
    if (options && typeof options === "object" && options.discard) {
      return makeEffect(async (ctx) => {
        for (const item of items) {
          await runEffect(item, ctx);
          throwIfInterrupted(ctx);
        }
        return undefined;
      });
    }
    return makeEffect(async (ctx) => {
      const out = [];
      for (const item of items) {
        out.push(await runEffect(item, ctx));
        throwIfInterrupted(ctx);
      }
      return out;
    });
  }
  if (isEffect(items) || (items && typeof items.then === "function")) return items;
  return makeEffect(async (ctx) => {
    const out = {};
    for (const [key, item] of Object.entries(items || {})) {
      out[key] = await runEffect(item, ctx);
      throwIfInterrupted(ctx);
    }
    return out;
  });
}
function forEachEffect(items, fn, options) {
  return makeEffect(async (ctx) => {
    const discard = !!(options && typeof options === "object" && options.discard);
    const out = [];
    for (const item of items || []) {
      throwIfInterrupted(ctx);
      let next;
      try {
        next = fn(item);
      } catch (error) {
        if (isWrappedCause(error)) throw error;
        throw wrapCause("die", error);
      }
      const value = await runEffect(next, ctx);
      if (!discard) out.push(value);
    }
    return discard ? undefined : out;
  });
}
function provide(effect, contextOrLayer) {
  return makeEffect(async (ctx) => {
    const provided = await resolveLayer(contextOrLayer, ctx);
    const merged = mergeContexts(ctx, provided);
    return runEffect(effect, merged);
  });
}
function lookupServiceOption(ctx, tag) {
  const found = lookupService(ctx || emptyContext, tag);
  return found.found ? Option.some(found.value) : Option.none();
}
function withFiber(effect, ctx, scope) {
  let resolve;
  let reject;
  let settled = false;
  const promise = new Promise((res, rej) => {
    resolve = (value) => {
      if (!settled) {
        settled = true;
        res(value);
      }
    };
    reject = (error) => {
      if (!settled) {
        settled = true;
        rej(error);
      }
    };
  });
  promise.catch(() => {});
  const token = { interrupted: false };
  const fiberCtx = mergeContexts(ctx || emptyContext, makeContext([[FiberTokenTag, token]]));
  const fiber = {
    _tag: "Fiber",
    _interrupted: false,
    _token: token,
    _promise: promise,
    join() {
      return makeEffect(() => promise);
    },
    await() {
      return makeEffect(async () => {
        try {
          return { _tag: "Success", value: await promise };
        } catch (error) {
          return failureExit(asWrappedCause(error));
        }
      });
    },
    interrupt() {
      return makeEffect(async () => {
        if (!fiber._interrupted) {
          fiber._interrupted = true;
          token.interrupted = true;
          reject(wrapCause("interrupt", { _tag: "Interrupt" }));
        }
        try {
          return await fiber.await()._run(emptyContext);
        } catch {
          return failureExit(wrapCause("interrupt", { _tag: "Interrupt" }));
        }
      });
    },
    interruptAs() {
      return fiber.interrupt();
    },
  };
  runEffect(effect, fiberCtx).then(resolve, reject);
  if (scope) {
    const finalizer = () => fiber.interrupt();
    if (typeof scope.addFinalizer === "function") scope.addFinalizer(finalizer);
    else if (Array.isArray(scope.finalizers)) scope.finalizers.push(finalizer);
  }
  return fiber;
}

function dual(arity, body) {
  return function (...args) {
    if (args.length >= arity) return body(...args);
    return (value) => body(value, ...args);
  };
}

function matchEffectImpl(cause, effect, handlers) {
  return makeEffect(async (ctx) => {
    try {
      const value = await runEffect(effect, ctx);
      let next;
      try {
        next = handlers.onSuccess ? handlers.onSuccess(value) : value;
      } catch (error) {
        if (isWrappedCause(error)) throw error;
        throw wrapCause("die", error);
      }
      return await runEffect(next, ctx);
    } catch (error) {
      const wrapped = asWrappedCause(error);
      if (!cause && wrapped.kind !== "fail") throw wrapped;
      if (!handlers.onFailure) throw wrapped;
      let next;
      try {
        next = handlers.onFailure(cause ? causeObjectFromWrapped(wrapped) : wrapped.error);
      } catch (handlerError) {
        if (isWrappedCause(handlerError)) throw handlerError;
        throw wrapCause("die", handlerError);
      }
      return await runEffect(next, ctx);
    }
  });
}

function matchImpl(cause, effect, handlers) {
  return makeEffect(async (ctx) => {
    try {
      const value = await runEffect(effect, ctx);
      try {
        return handlers.onSuccess ? handlers.onSuccess(value) : value;
      } catch (error) {
        if (isWrappedCause(error)) throw error;
        throw wrapCause("die", error);
      }
    } catch (error) {
      const wrapped = asWrappedCause(error);
      if (!cause && wrapped.kind !== "fail") throw wrapped;
      if (!handlers.onFailure) throw wrapped;
      try {
        return handlers.onFailure(cause ? causeObjectFromWrapped(wrapped) : wrapped.error);
      } catch (handlerError) {
        if (isWrappedCause(handlerError)) throw handlerError;
        throw wrapCause("die", handlerError);
      }
    }
  });
}

const TimeoutException = { _tag: "TimeoutException", message: "Effect timed out" };

function dieInterruptEffect() {
  return makeEffect(async () => {
    throw wrapCause("interrupt", { _tag: "Interrupt" });
  });
}

function timeoutEffect(effect, duration) {
  return makeEffect(async (ctx) => {
    const ms = Math.max(0, toMillis(duration));
    const timeout = new Promise((_, reject) => {
      later(() => reject(wrapCause("fail", TimeoutException)), ms);
    });
    return Promise.race([runEffect(effect, ctx), timeout]);
  });
}
function isTimeoutThrown(error) {
  const wrapped = asWrappedCause(error);
  return wrapped.kind === "fail" && wrapped.error === TimeoutException;
}

const Effect = {
  gen: (fn) =>
    makeEffect((ctx) => {
      const gen = fn();
      if (gen && typeof gen.next === "function") return drive(gen, ctx);
      return runEffect(gen, ctx);
    }),
  fn: function (name) {
    const build = (fn) => {
      const wrapped = function (...args) {
        return makeEffect((ctx) => {
          const result = fn.apply(this, args);
          if (result && typeof result.next === "function") return drive(result, ctx);
          return runEffect(result, ctx);
        });
      };
      return wrapped;
    };
    if (typeof name === "function") return build(name);
    return (fn) => build(fn);
  },
  fnUntraced: function (name) {
    if (typeof name === "function") return Effect.fn(name);
    return (fn) => Effect.fn(name)(fn);
  },
  succeed,
  fail,
  failCause: (cause) =>
    makeEffect(async () => {
      throw wrappedFromCauseObject(normalizeCause(cause));
    }),
  die,
  sync,
  suspend,
  try: tryEffect,
  tryPromise: tryPromiseEffect,
  promise,
  async: asyncEffect,
  callback,
  flatMap: dual(2, (effect, fn) => flatMap(effect, fn)),
  map: dual(2, (effect, fn) => map(effect, fn)),
  tap: dual(2, (effect, fn) => flatMap(effect, (value) => map(fn(value), () => value))),
  andThen: dual(2, (effect, next) =>
    flatMap(effect, (value) => (typeof next === "function" ? next(value) : next)),
  ),
  zip: dual(2, (left, right) => map(all([left, right]), ([a, b]) => [a, b])),
  zipWith: dual(3, (left, right, fn) => map(all([left, right]), ([a, b]) => fn(a, b))),
  all,
  forEach: function (...args) {
    if (args.length === 1 && typeof args[0] === "function") {
      const fn = args[0];
      return (items, options) => forEachEffect(items, fn, options);
    }
    return forEachEffect(args[0], args[1], args[2]);
  },
  catchAll: function (...args) {
    if (args.length === 1 && typeof args[0] === "function") {
      const fn = args[0];
      return (effect) => catchAll(effect, fn);
    }
    return catchAll(args[0], args[1]);
  },
  catch: function (...args) {
    return Effect.catchAll(...args);
  },
  catchCause: function (...args) {
    if (args.length === 1 && typeof args[0] === "function") {
      const fn = args[0];
      return (effect) => catchCause(effect, fn);
    }
    return catchCause(args[0], args[1]);
  },
  catchTag: function (...args) {
    if (args.length === 2 && typeof args[0] === "string") {
      const tag = args[0];
      const fn = args[1];
      return (effect) => catchTag(effect, tag, fn);
    }
    return catchTag(args[0], args[1], args[2]);
  },
  catchTags: function (...args) {
    if (args.length === 1) {
      const handlers = args[0];
      return (effect) => catchTags(effect, handlers);
    }
    return catchTags(args[0], args[1]);
  },
  catchIf: function (...args) {
    if (args.length === 2) {
      const predicate = args[0];
      const fn = args[1];
      return catchIf(predicate, fn);
    }
    return catchIf(args[1], args[2])(args[0]);
  },
  catchCauseIf: function (...args) {
    if (args.length === 2) {
      const predicate = args[0];
      const fn = args[1];
      return (effect) => catchCauseIf(effect, predicate, fn);
    }
    return catchCauseIf(args[0], args[1], args[2]);
  },
  catchDefect: function (...args) {
    const run = (effect, fn) =>
      makeEffect(async (ctx) => {
        try {
          return await runEffect(effect, ctx);
        } catch (error) {
          const wrapped = asWrappedCause(error);
          if (wrapped.kind !== "die") throw wrapped;
          let next;
          try {
            next = fn(wrapped.error);
          } catch (handlerError) {
            if (isWrappedCause(handlerError)) throw handlerError;
            throw wrapCause("die", handlerError);
          }
          return runEffect(next, ctx);
        }
      });
    if (args.length === 1) {
      const fn = args[0];
      return (effect) => run(effect, fn);
    }
    return run(args[0], args[1]);
  },
  catchAllDefect: function (...args) {
    return Effect.catchDefect(...args);
  },
  mapError: dual(2, (effect, fn) =>
    makeEffect(async (ctx) => {
      try {
        return await runEffect(effect, ctx);
      } catch (error) {
        const wrapped = asWrappedCause(error);
        if (wrapped.kind !== "fail") throw wrapped;
        let mapped;
        try {
          mapped = fn(wrapped.error);
        } catch (handlerError) {
          if (isWrappedCause(handlerError)) throw handlerError;
          throw wrapCause("die", handlerError);
        }
        throw wrapCause("fail", mapped);
      }
    }),
  ),
  mapErrorCause: dual(2, (effect, fn) =>
    makeEffect(async (ctx) => {
      try {
        return await runEffect(effect, ctx);
      } catch (error) {
        const cause = causeObjectFromWrapped(asWrappedCause(error));
        let mapped;
        try {
          mapped = fn(cause);
        } catch (handlerError) {
          if (isWrappedCause(handlerError)) throw handlerError;
          throw wrapCause("die", handlerError);
        }
        throw isCauseObject(mapped) || isWrappedCause(mapped)
          ? asWrappedCause(mapped)
          : wrapCause("fail", mapped);
      }
    }),
  ),
  mapBoth: function (effect, options) {
    if (arguments.length === 1) {
      const opts = effect;
      return (inner) => Effect.mapBoth(inner, opts);
    }
    return catchAll(
      map(effect, options.onSuccess),
      (error) => fail(options.onFailure(error)),
    );
  },
  orElse: function (...args) {
    if (args.length === 1) {
      const that = args[0];
      return (effect) =>
        catchAll(effect, (error) => (typeof that === "function" ? that(error) : that));
    }
    const [effect, that] = args;
    return catchAll(effect, (error) => (typeof that === "function" ? that(error) : that));
  },
  orElseSucceed: function (...args) {
    const run = (effect, fn) =>
      catchAll(effect, () => succeed(typeof fn === "function" ? fn() : fn));
    if (args.length === 1) {
      const fn = args[0];
      return (effect) => run(effect, fn);
    }
    return run(args[0], args[1]);
  },
  orElseFail: (fn) => (effect) =>
    catchAll(effect, (error) => fail(typeof fn === "function" ? fn(error) : fn)),
  orDie: dual(1, (effect) =>
    makeEffect(async (ctx) => {
      try {
        return await runEffect(effect, ctx);
      } catch (error) {
        const wrapped = asWrappedCause(error);
        if (wrapped.kind === "fail") throw wrapCause("die", wrapped.error);
        throw wrapped;
      }
    }),
  ),
  orDieWith: dual(2, (effect, fn) =>
    makeEffect(async (ctx) => {
      try {
        return await runEffect(effect, ctx);
      } catch (error) {
        const wrapped = asWrappedCause(error);
        if (wrapped.kind !== "fail") throw wrapped;
        let defect;
        try {
          defect = fn(wrapped.error);
        } catch (handlerError) {
          if (isWrappedCause(handlerError)) throw handlerError;
          throw wrapCause("die", handlerError);
        }
        throw wrapCause("die", defect);
      }
    }),
  ),
  ignore: (effect) =>
    makeEffect(async (ctx) => {
      try {
        await runEffect(effect, ctx);
        return undefined;
      } catch (error) {
        const wrapped = asWrappedCause(error);
        if (wrapped.kind === "interrupt") throw wrapped;
        return undefined;
      }
    }),
  as: dual(2, (effect, value) => map(effect, () => value)),
  asVoid: (effect) => map(effect, () => undefined),
  void: succeed(undefined),
  undefined: succeed(undefined),
  never: makeEffect(() => new Promise(() => {})),
  sleep: (duration) => makeEffect(() => sleepMillis(toMillis(duration))),
  fork: (effect) => makeEffect((ctx) => withFiber(effect, ctx, null)),
  forkScoped: (effect) =>
    makeEffect((ctx) => withFiber(effect, ctx, currentScope(ctx))),
  forkChild: (effect) => makeEffect((ctx) => withFiber(effect, ctx, null)),
  forkDaemon: (effect) => makeEffect((ctx) => withFiber(effect, ctx, null)),
  forkDetach: (effect) => makeEffect((ctx) => withFiber(effect, ctx, null)),
  forkIn: (effect, scope) => makeEffect((ctx) => withFiber(effect, ctx, scope)),
  race: (left, right) => makeEffect(() => Promise.race([runEffect(left), runEffect(right)])),
  raceAll: (effects) => makeEffect(() => Promise.race(effects.map((effect) => runEffect(effect)))),
  timeout: (effect, duration) => timeoutEffect(effect, duration),
  timeoutOption: function (...args) {
    const run = (effect, duration) =>
      makeEffect(async (ctx) => {
        try {
          return Option.some(await runEffect(timeoutEffect(effect, duration), ctx));
        } catch (error) {
          if (isTimeoutThrown(error)) {
            return Option.none();
          }
          throw error;
        }
      });
    if (args.length === 1) {
      const value = args[0];
      return (effect) => {
        if (value && typeof value === "object" && ("duration" in value || "orElse" in value)) {
          return Effect.timeoutOrElse(effect, value);
        }
        return run(effect, value);
      };
    }
    return run(args[0], args[1]);
  },
  timeoutOrElse: function (...args) {
    const run = (effect, options) =>
      makeEffect(async (ctx) => {
        try {
          return await runEffect(timeoutEffect(effect, options.duration), ctx);
        } catch (error) {
          if (isTimeoutThrown(error)) {
            const fallback = options.orElse;
            return runEffect(typeof fallback === "function" ? fallback() : fallback, ctx);
          }
          throw error;
        }
      });
    if (args.length === 1) {
      const options = args[0];
      return (effect) => run(effect, options);
    }
    return run(args[0], args[1]);
  },
  addFinalizer: (finalizer) =>
    makeEffect((ctx) => {
      const scope = currentScope(ctx);
      if (!scope.closed) {
        scope.finalizers.push(typeof finalizer === "function" ? finalizer : () => finalizer);
      }
    }),
  scoped: (effect) =>
    makeEffect(async (ctx) => {
      const scope = makeScope();
      const scopedCtx = withScope(ctx, scope);
      let exit = { _tag: "Success", value: undefined };
      try {
        const value = await runEffect(effect, scopedCtx);
        exit = { _tag: "Success", value };
        return value;
      } catch (error) {
        exit = failureExit(asWrappedCause(error));
        throw error;
      } finally {
        await runFinalizers(scope, exit);
      }
    }),
  scope: makeEffect((ctx) => currentScope(ctx)),
  scopeWith: (fn) => makeEffect((ctx) => runEffect(fn(currentScope(ctx)), ctx)),
  acquireRelease: (acquire, release) =>
    makeEffect(async (ctx) => {
      const value = await runEffect(acquire, ctx);
      const finalizer = (exit) => {
        try {
          return typeof release === "function" ? release(value, exit) : release;
        } catch (error) {
          return fail(error);
        }
      };
      const scope = currentScope(ctx);
      if (!scope.closed) scope.finalizers.push(finalizer);
      return value;
    }),
  acquireUseRelease: (acquire, use, release) =>
    makeEffect(async (ctx) => {
      const value = await runEffect(acquire, ctx);
      let exit = { _tag: "Success", value: undefined };
      try {
        const result = await runEffect(use(value), ctx);
        exit = { _tag: "Success", value: result };
        return result;
      } catch (error) {
        exit = failureExit(asWrappedCause(error));
        throw error;
      } finally {
        try {
          await runEffect(release(value, exit), ctx);
        } catch {
          // release failure does not mask the use result here
        }
      }
    }),
  provide: function (...args) {
    if (args.length === 1) {
      const layer = args[0];
      return (effect) => provide(effect, layer);
    }
    return provide(args[0], args[1]);
  },
  provideService: function (...args) {
    if (args.length === 2) {
      const [tag, value] = args;
      return (effect) => provide(effect, makeContext([[tag, value]]));
    }
    return provide(args[0], makeContext([[args[1], args[2]]]));
  },
  provideServiceEffect: function (...args) {
    const run = (effect, tag, effectValue) =>
      makeEffect(async (ctx) => {
        const value = await runEffect(effectValue, ctx);
        return runEffect(effect, mergeContexts(ctx, makeContext([[tag, value]])));
      });
    if (args.length === 2) {
      const [tag, effectValue] = args;
      return (effect) => run(effect, tag, effectValue);
    }
    return run(args[0], args[1], args[2]);
  },
  provideContext: function (...args) {
    if (args.length === 1) {
      const context = args[0];
      return (effect) => provide(effect, context);
    }
    return provide(args[0], args[1]);
  },
  context: () => makeEffect((ctx) => ctx || emptyContext),
  contextWith: (fn) => makeEffect((ctx) => fn(ctx || emptyContext)),
  contextWithEffect: (fn) => makeEffect((ctx) => runEffect(fn(ctx || emptyContext), ctx)),
  service: (tag) => makeEffect((ctx) => getService(ctx || emptyContext, tag)),
  serviceOption: (tag) => makeEffect((ctx) => lookupServiceOption(ctx, tag)),
  updateService: (tag, fn) =>
    makeEffect((ctx) => {
      const current = getService(ctx || emptyContext, tag);
      return (ctx || emptyContext).add(tag, fn(current));
    }),
  result: (effect) =>
    makeEffect(async (ctx) => {
      try {
        return { _tag: "Success", value: await runEffect(effect, ctx) };
      } catch (error) {
        const wrapped = asWrappedCause(error);
        if (wrapped.kind !== "fail") throw wrapped;
        return { _tag: "Failure", error: wrapped.error };
      }
    }),
  exit: (effect) =>
    makeEffect(async (ctx) => {
      try {
        return { _tag: "Success", value: await runEffect(effect, ctx) };
      } catch (error) {
        return failureExit(asWrappedCause(error));
      }
    }),
  option: (effect) =>
    makeEffect(async (ctx) => {
      try {
        return Option.some(await runEffect(effect, ctx));
      } catch (error) {
        const wrapped = asWrappedCause(error);
        if (wrapped.kind !== "fail") throw wrapped;
        return Option.none();
      }
    }),
  either: (effect) =>
    makeEffect(async (ctx) => {
      try {
        return Either.right(await runEffect(effect, ctx));
      } catch (error) {
        const wrapped = asWrappedCause(error);
        if (wrapped.kind !== "fail") throw wrapped;
        return Either.left(wrapped.error);
      }
    }),
  match: function (...args) {
    if (args.length === 1 && args[0] && typeof args[0] === "object" && ("onSuccess" in args[0] || "onFailure" in args[0])) {
      const handlers = args[0];
      return (effect) => matchImpl(false, effect, handlers);
    }
    return matchImpl(false, args[0], args[1]);
  },
  matchCause: function (...args) {
    if (args.length === 1 && args[0] && typeof args[0] === "object" && ("onSuccess" in args[0] || "onFailure" in args[0])) {
      const handlers = args[0];
      return (effect) => matchImpl(true, effect, handlers);
    }
    return matchImpl(true, args[0], args[1]);
  },
  matchEffect: function (...args) {
    if (args.length === 1 && args[0] && typeof args[0] === "object" && ("onSuccess" in args[0] || "onFailure" in args[0])) {
      const handlers = args[0];
      return (effect) => matchEffectImpl(false, effect, handlers);
    }
    return matchEffectImpl(false, args[0], args[1]);
  },
  matchCauseEffect: function (...args) {
    if (args.length === 1 && args[0] && typeof args[0] === "object" && ("onSuccess" in args[0] || "onFailure" in args[0])) {
      const handlers = args[0];
      return (effect) => matchEffectImpl(true, effect, handlers);
    }
    return matchEffectImpl(true, args[0], args[1]);
  },
  filterOrFail: function (...args) {
    const run = (effect, predicate, orElse) =>
      makeEffect(async (ctx) => {
        const value = await runEffect(effect, ctx);
        let ok = false;
        try {
          ok = predicate(value);
        } catch (error) {
          throw orElse !== undefined ? (typeof orElse === "function" ? orElse(value) : orElse) : error;
        }
        if (ok) return value;
        throw orElse !== undefined
          ? typeof orElse === "function"
            ? orElse(value)
            : orElse
          : new Error("Expected filter to hold");
      });
    if (args.length === 2 && typeof args[0] === "function") {
      const [predicate, orElse] = args;
      return (effect) => run(effect, predicate, orElse);
    }
    return run(args[0], args[1], args[2]);
  },
  fromResult: (result) => {
    if (result && result._tag === "Success") return succeed(result.value);
    if (result && result._tag === "Failure") return fail(result.cause);
    if (result && (result._tag === "Ok" || result._tag === "Success")) {
      return succeed(result.success !== undefined ? result.success : result.value);
    }
    if (Result.isSuccess(result)) {
      return succeed(result.success !== undefined ? result.success : result.value);
    }
    if (Result.isFailure(result)) {
      return fail(result.failure !== undefined ? result.failure : result.error);
    }
    return succeed(result);
  },
  runPromise: (effect, options) => runEffect(effect, options && options.context),
  runPromiseExit: (effect, options) =>
    runEffect(effect, options && options.context).then(
      (value) => ({ _tag: "Success", value }),
      (cause) => failureExit(asWrappedCause(cause)),
    ),
  runPromiseExitWith: (effect, options) => Effect.runPromiseExit(effect, options),
  runPromiseWith: (options, effect) =>
    runEffect(effect, options && options.context ? options.context : options),
  runSync: (effect) => {
    let state = 0;
    let value;
    let error;
    runEffect(effect).then(
      (v) => {
        state = 1;
        value = v;
      },
      (e) => {
        state = 2;
        error = e;
      },
    );
    if (state === 0) throw error || new Error("Effect did not settle synchronously");
    if (state === 2) throw error;
    return value;
  },
  runSyncExit: (effect) => {
    let result;
    runEffect(effect).then(
      (value) => (result = { _tag: "Success", value }),
      (cause) => (result = failureExit(asWrappedCause(cause))),
    );
    return result || { _tag: "Failure", cause: new Error("pending") };
  },
  runFork: (effect) => withFiber(effect, emptyContext, null),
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
      let exit = { _tag: "Success", value: undefined };
      try {
        const value = await runEffect(effect, ctx);
        exit = { _tag: "Success", value };
        return value;
      } catch (error) {
        exit = failureExit(asWrappedCause(error));
        throw error;
      } finally {
        await runEffect(typeof finalizer === "function" ? finalizer(exit) : finalizer, ctx);
      }
    }),
  ),
  ensure: dual(2, (effect, finalizer) => Effect.ensuring(effect, finalizer)),
  onExit: dual(2, (effect, fn) =>
    makeEffect(async (ctx) => {
      let exit;
      try {
        const value = await runEffect(effect, ctx);
        exit = { _tag: "Success", value };
        return value;
      } catch (error) {
        exit = failureExit(asWrappedCause(error));
        throw error;
      } finally {
        await runEffect(fn(exit), ctx);
      }
    }),
  ),
  onError: dual(2, (effect, fn) =>
    catchCause(effect, (cause) =>
      flatMap(
        (() => {
          try {
            return fn(cause);
          } catch (error) {
            if (isWrappedCause(error)) throw error;
            throw wrapCause("die", error);
          }
        })(),
        () => {
          throw wrappedFromCauseObject(cause);
        },
      ),
    ),
  ),
  tapError: dual(2, (effect, fn) =>
    catchAll(effect, (error) =>
      flatMap(
        (() => {
          try {
            return fn(error);
          } catch (handlerError) {
            if (isWrappedCause(handlerError)) throw handlerError;
            throw wrapCause("die", handlerError);
          }
        })(),
        () => fail(error),
      ),
    ),
  ),
  tapCause: dual(2, (effect, fn) =>
    catchCause(effect, (cause) =>
      flatMap(
        (() => {
          try {
            return fn(cause);
          } catch (handlerError) {
            if (isWrappedCause(handlerError)) throw handlerError;
            throw wrapCause("die", handlerError);
          }
        })(),
        () => {
          throw wrappedFromCauseObject(cause);
        },
      ),
    ),
  ),
  tapErrorCause: dual(2, (effect, fn) => Effect.tapCause(effect, fn)),
  tapDefect: dual(2, (effect, fn) =>
    makeEffect(async (ctx) => {
      try {
        return await runEffect(effect, ctx);
      } catch (error) {
        const wrapped = asWrappedCause(error);
        if (wrapped.kind !== "die") throw wrapped;
        let next;
        try {
          next = fn(wrapped.error);
        } catch (handlerError) {
          if (isWrappedCause(handlerError)) throw handlerError;
          throw wrapCause("die", handlerError);
        }
        await runEffect(next, ctx);
        throw wrapped;
      }
    }),
  ),
  onInterrupt: dual(2, (effect, fn) =>
    makeEffect(async (ctx) => {
      try {
        return await runEffect(effect, ctx);
      } catch (error) {
        const wrapped = asWrappedCause(error);
        if (wrapped.kind !== "interrupt") throw wrapped;
        let next;
        try {
          next = fn();
        } catch (handlerError) {
          if (isWrappedCause(handlerError)) throw handlerError;
          throw wrapCause("die", handlerError);
        }
        await runEffect(next, ctx);
        throw wrapped;
      }
    }),
  ),
  uninterruptible: (effect) =>
    makeEffect((ctx) =>
      runEffect(
        effect,
        mergeContexts(ctx || emptyContext, makeContext([[FiberTokenTag, { interrupted: false }]])),
      ),
    ),
  uninterruptibleMask: (fn) =>
    makeEffect((ctx) => {
      const maskedCtx = mergeContexts(
        ctx || emptyContext,
        makeContext([[FiberTokenTag, { interrupted: false }]]),
      );
      const restore = (effect) => makeEffect((restoreCtx) => runEffect(effect, restoreCtx));
      let next;
      try {
        next = fn(restore);
      } catch (error) {
        if (isWrappedCause(error)) throw error;
        throw wrapCause("die", error);
      }
      return runEffect(next, maskedCtx);
    }),
  retry: function (...args) {
    if (args.length === 1) {
      const options = args[0];
      return (effect) => retryEffect(effect, options);
    }
    return retryEffect(args[0], args[1]);
  },
  schedule: function (...args) {
    if (args.length === 1) {
      const options = args[0];
      return (effect) => scheduleEffectRun(effect, options);
    }
    return scheduleEffectRun(args[0], args[1]);
  },
  repeat: function (...args) {
    if (args.length === 1) {
      const options = args[0];
      return (effect) => repeatEffect(effect, options);
    }
    return repeatEffect(args[0], args[1]);
  },
  forever: (effect) =>
    makeEffect(async (ctx) => {
      for (;;) {
        await runEffect(effect, ctx);
        await Promise.resolve();
      }
    }),
  withSpan: (effect) => effect,
  annotate: () => (effect) => effect,
  annotateLogs: () => (effect) => effect,
  log: (..._args) => sync(() => undefined),
  logInfo: (..._args) => sync(() => undefined),
  logDebug: (..._args) => sync(() => undefined),
  logWarning: (..._args) => sync(() => undefined),
  logError: (..._args) => sync(() => undefined),
  yieldNow: () =>
    makeEffect(async () => {
      await Promise.resolve();
      return undefined;
    }),
  interrupt: dieInterruptEffect(),
};

// ---------------------------------------------------------------------------
// Small data libraries

function attachPipe(value) {
  if (value && typeof value === "object" && typeof value.pipe !== "function") {
    Object.defineProperty(value, "pipe", {
      configurable: true,
      enumerable: false,
      value: function (...fns) {
        return fns.reduce((current, fn) => (typeof fn === "function" ? fn(current) : current), value);
      },
    });
  }
  if (value && typeof value === "object" && typeof value[Symbol.iterator] !== "function") {
    Object.defineProperty(value, Symbol.iterator, {
      configurable: true,
      enumerable: false,
      value: function* () {
        return yield this;
      },
    });
  }
  return value;
}

function parseDurationString(text) {
  const match = String(text)
    .trim()
    .match(/^(\d+(?:\.\d+)?)\s*(millis|milliseconds?|ms|seconds?|secs?|s|minutes?|mins?|m|hours?|hrs?|h|days?|d)$/i);
  if (!match) return NaN;
  const amount = Number(match[1]);
  const unit = match[2].toLowerCase();
  if (unit === "ms" || unit.startsWith("milli")) return amount;
  if (unit === "s" || unit.startsWith("sec")) return amount * 1000;
  if (unit === "m" || unit.startsWith("min")) return amount * 60_000;
  if (unit === "h" || unit.startsWith("hour") || unit.startsWith("hr")) return amount * 3_600_000;
  if (unit === "d" || unit.startsWith("day")) return amount * 86_400_000;
  return NaN;
}

function toMillis(duration) {
  if (typeof duration === "number") return duration;
  if (typeof duration === "string") {
    const parsed = parseDurationString(duration);
    return Number.isNaN(parsed) ? 0 : parsed;
  }
  if (duration && typeof duration === "object") {
    if (typeof duration.toMillis === "function") return duration.toMillis();
    if (typeof duration.millis === "function") return duration.millis();
    if (typeof duration.value === "number") return duration.value;
    if (typeof duration.valueOf === "function") {
      const value = duration.valueOf();
      if (typeof value === "number") return value;
    }
  }
  return 0;
}

function makeDuration(ms) {
  return {
    _tag: "Duration",
    value: ms,
    millis: () => ms,
    toMillis: () => ms,
    toMinutes: () => ms / 60_000,
    pipe(...fns) {
      return fns.reduce((current, fn) => (typeof fn === "function" ? fn(current) : current), this);
    },
  };
}

const Duration = {
  millis: (n) => makeDuration(n),
  seconds: (n) => makeDuration(n * 1000),
  minutes: (n) => makeDuration(n * 60_000),
  hours: (n) => makeDuration(n * 3_600_000),
  days: (n) => makeDuration(n * 86_400_000),
  zero: makeDuration(0),
  infinity: makeDuration(Number.POSITIVE_INFINITY),
  toMillis,
  toMinutes: (duration) => toMillis(duration) / 60_000,
  isFinite: (duration) => Number.isFinite(toMillis(duration)),
  isGreaterThan: (left, right) => toMillis(left) > toMillis(right),
  isGreaterThanOrEqualTo: (left, right) => toMillis(left) >= toMillis(right),
  isLessThan: (left, right) => toMillis(left) < toMillis(right),
  isLessThanOrEqualTo: (left, right) => toMillis(left) <= toMillis(right),
  max: (a, b) => makeDuration(Math.max(toMillis(a), toMillis(b))),
  sum: (a, b) => makeDuration(toMillis(a) + toMillis(b)),
  times: (duration, times) => makeDuration(toMillis(duration) * times),
  decode: (value) =>
    attachPipe({ _tag: "Right", right: makeDuration(toMillis(value)) }),
};

const Option = {
  some: (value) => attachPipe({ _tag: "Some", value }),
  none: () => attachPipe({ _tag: "None" }),
  isSome: (option) => !!(option && option._tag === "Some"),
  isNone: (option) => !option || option._tag === "None",
  getOrUndefined: (option) => (option && option._tag === "Some" ? option.value : undefined),
  getOrElse: function (...args) {
    const read = (option, fallback) =>
      option && option._tag === "Some"
        ? option.value
        : typeof fallback === "function"
          ? fallback()
          : fallback;
    if (args.length === 1 && typeof args[0] === "function") {
      const fallback = args[0];
      return (option) => read(option, fallback);
    }
    return read(args[0], args[1]);
  },
  getOrThrow: (option, onNone) => {
    if (option && option._tag === "Some") return option.value;
    throw typeof onNone === "function" ? onNone() : onNone || new Error("Expected Some");
  },
  map: function (...args) {
    const apply = (option, fn) =>
      option && option._tag === "Some" ? Option.some(fn(option.value)) : Option.none();
    if (args.length === 1 && typeof args[0] === "function") {
      const fn = args[0];
      return (option) => apply(option, fn);
    }
    return apply(args[0], args[1]);
  },
  flatMap: function (...args) {
    const apply = (option, fn) =>
      option && option._tag === "Some" ? fn(option.value) : Option.none();
    if (args.length === 1 && typeof args[0] === "function") {
      const fn = args[0];
      return (option) => apply(option, fn);
    }
    return apply(args[0], args[1]);
  },
  filter: function (...args) {
    const apply = (option, predicate) =>
      option && option._tag === "Some" && predicate(option.value) ? option : Option.none();
    if (args.length === 1 && typeof args[0] === "function") {
      const predicate = args[0];
      return (option) => apply(option, predicate);
    }
    return apply(args[0], args[1]);
  },
  match: (option, handlers) =>
    option && option._tag === "Some" ? handlers.onSome(option.value) : handlers.onNone(),
  matchEffect: (option, handlers) =>
    option && option._tag === "Some" ? handlers.onSome(option.value) : handlers.onNone(),
  fromNullable: (value) => (value === null || value === undefined ? Option.none() : Option.some(value)),
  fromNullishOr: (value) => (value === null || value === undefined ? Option.none() : Option.some(value)),
  fromUndefinedOr: (value) => (value === undefined ? Option.none() : Option.some(value)),
  fromResult: (result) =>
    result && (result._tag === "Success" || result._tag === "Ok")
      ? Option.some(result.success !== undefined ? result.success : result.value)
      : Option.none(),
  all: (options) => {
    const out = [];
    for (const option of options || []) {
      if (!option || option._tag !== "Some") return Option.none();
      out.push(option.value);
    }
    return Option.some(out);
  },
  firstSomeOf: (options) => {
    for (const option of options || []) {
      if (option && option._tag === "Some") return option;
    }
    return Option.none();
  },
  toArray: (option) => (option && option._tag === "Some" ? [option.value] : []),
  liftThrowable: (fn) => (...args) => {
    try {
      return Option.some(fn(...args));
    } catch {
      return Option.none();
    }
  },
};

const Either = {
  right: (value) => attachPipe({ _tag: "Right", right: value }),
  left: (value) => attachPipe({ _tag: "Left", left: value }),
  isRight: (value) => !!(value && value._tag === "Right"),
  isLeft: (value) => !!(value && value._tag === "Left"),
  match: (value, handlers) =>
    value && value._tag === "Right" ? handlers.onRight(value.right) : handlers.onLeft(value.left),
  matchEffect: (value, handlers) =>
    value && value._tag === "Right" ? handlers.onRight(value.right) : handlers.onLeft(value.left),
  map: (value, fn) =>
    value && value._tag === "Right" ? Either.right(fn(value.right)) : value,
  mapLeft: (value, fn) =>
    value && value._tag === "Left" ? Either.left(fn(value.left)) : value,
  flatMap: (value, fn) =>
    value && value._tag === "Right" ? fn(value.right) : value,
  getOrThrow: (value) => {
    if (value && value._tag === "Right") return value.right;
    throw value && value.left;
  },
  merge: (value) => (value && value._tag === "Right" ? value.right : value && value.left),
};

const Result = {
  succeed: (value) => attachPipe({ _tag: "Success", success: value, value }),
  fail: (error) => attachPipe({ _tag: "Failure", failure: error, error }),
  isSuccess: (value) =>
    !!(value && (value._tag === "Success" || value._tag === "Ok")),
  isFailure: (value) =>
    !!(value && (value._tag === "Failure" || value._tag === "Err")),
  getOrThrow: (value) => {
    if (Result.isSuccess(value)) return value.success !== undefined ? value.success : value.value;
    throw value && (value.failure !== undefined ? value.failure : value.error);
  },
  getOrElse: (value, fallback) => {
    if (Result.isSuccess(value)) return value.success !== undefined ? value.success : value.value;
    return typeof fallback === "function"
      ? fallback(value && (value.failure !== undefined ? value.failure : value.error))
      : fallback;
  },
  try: (options) => {
    try {
      const value = typeof options === "function" ? options() : options.try();
      return Result.succeed(value);
    } catch (error) {
      const mapped =
        options && typeof options === "object" && typeof options.catch === "function"
          ? options.catch(error)
          : error;
      return Result.fail(mapped);
    }
  },
  tryPromise: async (options) => {
    try {
      const value = await (typeof options === "function" ? options() : options.try());
      return Result.succeed(value);
    } catch (error) {
      const mapped =
        options && typeof options === "object" && typeof options.catch === "function"
          ? options.catch(error)
          : error;
      return Result.fail(mapped);
    }
  },
  gen: (fn) => {
    let gen;
    try {
      gen = fn();
    } catch (error) {
      return Result.fail(error);
    }
    if (!gen || typeof gen.next !== "function") return Result.succeed(gen);
    let input;
    for (;;) {
      let step;
      try {
        step = gen.next(input);
      } catch (error) {
        return Result.fail(error);
      }
      if (step.done) {
        const value = step.value;
        if (Result.isSuccess(value) || Result.isFailure(value)) return value;
        return Result.succeed(value);
      }
      const yielded = step.value;
      if (Result.isFailure(yielded)) return yielded;
      if (Result.isSuccess(yielded)) {
        input = yielded.success !== undefined ? yielded.success : yielded.value;
      } else {
        input = yielded;
      }
    }
  },
  map: function (...args) {
    const apply = (result, fn) =>
      Result.isSuccess(result)
        ? Result.succeed(fn(result.success !== undefined ? result.success : result.value))
        : result;
    if (args.length === 1 && typeof args[0] === "function") {
      const fn = args[0];
      return (result) => apply(result, fn);
    }
    return apply(args[0], args[1]);
  },
  mapError: function (...args) {
    const apply = (result, fn) =>
      Result.isFailure(result)
        ? Result.fail(fn(result.failure !== undefined ? result.failure : result.error))
        : result;
    if (args.length === 1 && typeof args[0] === "function") {
      const fn = args[0];
      return (result) => apply(result, fn);
    }
    return apply(args[0], args[1]);
  },
  flatMap: function (...args) {
    const apply = (result, fn) =>
      Result.isSuccess(result)
        ? fn(result.success !== undefined ? result.success : result.value)
        : result;
    if (args.length === 1 && typeof args[0] === "function") {
      const fn = args[0];
      return (result) => apply(result, fn);
    }
    return apply(args[0], args[1]);
  },
  match: (result, handlers) =>
    Result.isSuccess(result)
      ? handlers.onSuccess(result.success !== undefined ? result.success : result.value)
      : handlers.onFailure(result.failure !== undefined ? result.failure : result.error),
  all: (results) => {
    const out = [];
    for (const result of results || []) {
      if (Result.isFailure(result)) return result;
      out.push(result.success !== undefined ? result.success : result.value);
    }
    return Result.succeed(out);
  },
};

const Exit = {
  void: attachPipe({ _tag: "Success", value: undefined }),
  succeed: (value) => attachPipe({ _tag: "Success", value }),
  fail: (error) => attachPipe({ _tag: "Failure", cause: { _tag: "Fail", error } }),
  die: (defect) => attachPipe({ _tag: "Failure", cause: { _tag: "Die", defect } }),
  failCause: (cause) => attachPipe({ _tag: "Failure", cause: normalizeCause(cause) }),
  isSuccess: (exit) => !!(exit && exit._tag === "Success"),
  isFailure: (exit) => !!(exit && exit._tag === "Failure"),
  hasInterrupts: (exit) => !!(exit && exit._tag === "Failure" && causeHasInterrupt(exit.cause)),
  hasInterruptsOnly: (exit) =>
    !!(exit && exit._tag === "Failure" && causeHasInterruptsOnly(exit.cause)),
  isInterrupted: (exit) => !!(exit && exit._tag === "Failure" && causeHasInterruptsOnly(exit.cause)),
  match: (exit, handlers) =>
    exit && exit._tag === "Success" ? handlers.onSuccess(exit.value) : handlers.onFailure(exit.cause),
  matchEffect: (exit, handlers) =>
    exit && exit._tag === "Success" ? handlers.onSuccess(exit.value) : handlers.onFailure(exit.cause),
};

function causeHasInterrupt(cause) {
  const normalized = normalizeCause(cause);
  if (!normalized || typeof normalized !== "object") return false;
  if (normalized._tag === "Interrupt") return true;
  if (normalized._tag === "Sequential" || normalized._tag === "Parallel") {
    return (normalized.reasons || []).some(causeHasInterrupt);
  }
  return false;
}

function causeHasInterruptsOnly(cause) {
  const normalized = normalizeCause(cause);
  if (!normalized || typeof normalized !== "object") return false;
  if (normalized._tag === "Interrupt") return true;
  if (normalized._tag === "Sequential" || normalized._tag === "Parallel") {
    const reasons = normalized.reasons || [];
    return reasons.length > 0 && reasons.every(causeHasInterruptsOnly);
  }
  return false;
}

function causeIsTimeout(cause) {
  if (!cause) return false;
  if (cause === TimeoutException) return true;
  if (isWrappedCause(cause)) {
    return cause.kind === "fail" && cause.error === TimeoutException;
  }
  const normalized = normalizeCause(cause);
  if (!normalized || typeof normalized !== "object") return false;
  if (normalized._tag === "Fail") {
    return normalized.error === TimeoutException || (normalized.error && normalized.error._tag === "TimeoutException");
  }
  if (normalized._tag === "Sequential" || normalized._tag === "Parallel") {
    return (normalized.reasons || []).some(causeIsTimeout);
  }
  return false;
}

function squashCause(cause) {
  if (isWrappedCause(cause)) return squashCause(causeObjectFromWrapped(cause));
  if (cause && typeof cause === "object") {
    if (cause._tag === "Fail") return cause.error;
    if (cause._tag === "Die") return cause.defect;
    if (cause._tag === "Interrupt" || cause._tag === "Empty") return cause;
    if (cause._tag === "Sequential" || cause._tag === "Parallel") {
      const reasons = cause.reasons || [];
      return reasons.length ? squashCause(reasons[0]) : cause;
    }
    if (cause.error !== undefined && cause._tag === undefined) return cause.error;
    if (cause.cause !== undefined && cause.cause !== cause) return squashCause(cause.cause);
  }
  return cause;
}

const Cause = {
  fail: (error) => ({ _tag: "Fail", error }),
  die: (defect) => ({ _tag: "Die", defect }),
  interrupt: { _tag: "Interrupt" },
  empty: { _tag: "Empty" },
  sequential: (left, right) => ({
    _tag: "Sequential",
    reasons: [normalizeCause(left), normalizeCause(right)],
  }),
  parallel: (left, right) => ({
    _tag: "Parallel",
    reasons: [normalizeCause(left), normalizeCause(right)],
  }),
  squash: squashCause,
  hasInterrupts: causeHasInterrupt,
  hasInterruptsOnly: causeHasInterruptsOnly,
  isTimeoutError: causeIsTimeout,
  pretty: (cause) => {
    const squashed = squashCause(cause);
    if (squashed && typeof squashed === "object" && squashed.message) return String(squashed.message);
    return typeof squashed === "string" ? squashed : String(squashed);
  },
};

function makeDeferredState() {
  let state = { done: false, ok: false, value: undefined };
  let resolve;
  let reject;
  const promise = new Promise((res, rej) => {
    resolve = res;
    reject = rej;
  });
  promise.catch(() => {});
  const settle = (ok, value) => {
    if (state.done) return false;
    state.done = true;
    state.ok = ok;
    state.value = value;
    if (ok) resolve(value);
    else reject(value);
    return true;
  };
  const deferred = {
    _tag: "Deferred",
    await: () => promise,
    done(exit) {
      if (exit && exit._tag === "Success") return settle(true, exit.value);
      if (exit && exit._tag === "Failure") {
        return settle(false, wrappedFromCauseObject(normalizeCause(exit.cause)));
      }
      if (isEffect(exit)) {
        runEffect(exit).then(
          (value) => settle(true, value),
          (error) => settle(false, asWrappedCause(error)),
        );
        return true;
      }
      return settle(true, exit);
    },
    doneUnsafe(exit) {
      return this.done(exit);
    },
    succeed(value) {
      return this.done(Exit.succeed(value));
    },
    fail(error) {
      return this.done(Exit.fail(error));
    },
    failCause(cause) {
      return this.done(Exit.failCause(cause));
    },
    isDone() {
      return state.done;
    },
    poll() {
      if (!state.done) return undefined;
      if (state.ok) return Exit.succeed(state.value);
      return isWrappedCause(state.value)
        ? Exit.failCause(causeObjectFromWrapped(state.value))
        : Exit.fail(state.value);
    },
  };
  return deferred;
}

const Deferred = {
  makeUnsafe: () => makeDeferredState(),
  make: () => sync(() => makeDeferredState()),
  await: (deferred) => makeEffect(() => deferred.await()),
  done: (deferred, exit) =>
    makeEffect(() => {
      deferred.done(exit);
    }),
  doneUnsafe: (deferred, exit) => deferred.doneUnsafe(exit),
  succeed: (deferred, value) =>
    makeEffect(() => {
      deferred.succeed(value);
    }),
  fail: (deferred, error) =>
    makeEffect(() => {
      deferred.fail(error);
    }),
  failCause: (deferred, cause) =>
    makeEffect(() => {
      deferred.failCause(cause);
    }),
  complete: (deferred, effect) =>
    makeEffect((ctx) => {
      runEffect(effect, ctx).then(
        (value) => deferred.succeed(value),
        (error) => deferred.fail(error),
      );
    }),
};

const Fiber = {
  join: (fiber) => fiber.join(),
  interrupt: (fiber) => fiber.interrupt(),
  await: (fiber) => fiber.await(),
  interruptAll: (fibers) => Effect.all((fibers || []).map((fiber) => fiber.interrupt())),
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
      return fns.reduce((value, fn) => (typeof fn === "function" ? fn(value) : value), stream);
    },
  };
  return stream;
}

function streamFromSource(source) {
  return makeStream(source);
}

function streamMap(stream, fn) {
  return makeStream(async function* () {
    for await (const item of stream) yield fn(item);
  });
}

function streamMapEffect(stream, fn) {
  return makeStream(async function* () {
    for await (const item of stream) yield await runEffect(fn(item));
  });
}

function streamFilter(stream, predicate) {
  return makeStream(async function* () {
    for await (const item of stream) {
      if (predicate(item)) yield item;
    }
  });
}

function streamFilterEffect(stream, fn) {
  return makeStream(async function* () {
    for await (const item of stream) {
      const result = await runEffect(fn(item));
      if (result && typeof result === "object" && "_tag" in result) {
        if (result._tag === "Some") yield result.value;
        else if (result._tag === "Right") yield result.right;
        else if (result._tag === "Success") yield result.value;
      } else if (result) {
        yield item;
      }
    }
  });
}

function streamRunForEach(stream, fn) {
  return makeEffect(async () => {
    for await (const item of stream) await runEffect(fn(item));
  });
}

function streamTap(stream, fn) {
  return makeStream(async function* () {
    for await (const item of stream) {
      await runEffect(fn(item));
      yield item;
    }
  });
}

const Stream = {
  empty: makeStream(async function* () {}),
  never: makeStream(async function* () {
    await new Promise(() => {});
  }),
  succeed: (value) =>
    makeStream(async function* () {
      yield value;
    }),
  fromIterable: (iterable) =>
    makeStream(async function* () {
      for (const item of iterable) yield item;
    }),
  fromEffect: (effect) =>
    makeStream(async function* () {
      yield await runEffect(effect);
    }),
  fromEffectRepeat: (effect) =>
    makeStream(async function* () {
      for (;;) yield await runEffect(effect);
    }),
  fromQueue: (queue) =>
    makeStream(async function* () {
      for (;;) {
        const item = await runEffect(queue.take);
        if (item && item._tag === "Done") return;
        yield item;
      }
    }),
  fromPubSub: (pubsub) =>
    makeStream(async function* () {
      if (pubsub && typeof pubsub.subscribe === "function") {
        const subscription = pubsub.subscribe();
        try {
          if (typeof subscription[Symbol.asyncIterator] === "function") {
            for await (const item of subscription) yield item;
          } else if (subscription && typeof subscription.take === "function") {
            for (;;) {
              const item = await runEffect(subscription.take);
              if (item && item._tag === "Done") return;
              yield item;
            }
          }
        } finally {
          if (subscription && typeof subscription.close === "function") subscription.close();
        }
      }
    }),
  make: (fn) => makeStream(async function* () { yield* fn(); }),
  unwrap: (effect) =>
    makeStream(async function* () {
      const inner = await runEffect(effect);
      yield* inner;
    }),
  map: function (...args) {
    if (args.length === 1) {
      const fn = args[0];
      return (stream) => streamMap(stream, fn);
    }
    return streamMap(args[0], args[1]);
  },
  mapEffect: function (...args) {
    if (args.length === 1) {
      const fn = args[0];
      return (stream) => streamMapEffect(stream, fn);
    }
    return streamMapEffect(args[0], args[1]);
  },
  tap: function (...args) {
    if (args.length === 1) {
      const fn = args[0];
      return (stream) => streamTap(stream, fn);
    }
    return streamTap(args[0], args[1]);
  },
  filter: function (...args) {
    if (args.length === 1) {
      const predicate = args[0];
      return (stream) => streamFilter(stream, predicate);
    }
    return streamFilter(args[0], args[1]);
  },
  filterEffect: function (...args) {
    if (args.length === 1) {
      const fn = args[0];
      return (stream) => streamFilterEffect(stream, fn);
    }
    return streamFilterEffect(args[0], args[1]);
  },
  filterMap: function (...args) {
    const apply = (stream, fn) =>
      makeStream(async function* () {
        for await (const item of stream) {
          const mapped = fn(item);
          if (mapped && mapped._tag === "Some") yield mapped.value;
          else if (mapped && mapped._tag === "Right") yield mapped.right;
          else if (mapped !== undefined && mapped !== null && !mapped._tag) yield mapped;
        }
      });
    if (args.length === 1) {
      const fn = args[0];
      return (stream) => apply(stream, fn);
    }
    return apply(args[0], args[1]);
  },
  flatMap: function (...args) {
    const apply = (stream, fn) =>
      makeStream(async function* () {
        for await (const item of stream) {
          const inner = await runEffect(fn(item));
          yield* inner;
        }
      });
    if (args.length === 1) {
      const fn = args[0];
      return (stream) => apply(stream, fn);
    }
    return apply(args[0], args[1]);
  },
  take: function (...args) {
    const apply = (stream, n) =>
      makeStream(async function* () {
        let count = 0;
        if (count >= n) return;
        for await (const item of stream) {
          if (count >= n) return;
          yield item;
          count += 1;
        }
      });
    if (args.length === 1) {
      const n = args[0];
      return (stream) => apply(stream, n);
    }
    return apply(args[0], args[1]);
  },
  debounce: function (...args) {
    const apply = (stream, duration) =>
      makeStream(async function* () {
        const ms = toMillis(duration);
        let pending;
        for await (const item of stream) {
          if (pending) clearTimer(pending);
          pending = later(() => {
            pending = undefined;
          }, ms);
          await sleepMillis(ms);
          if (pending === undefined) {
            yield item;
          } else {
            clearTimer(pending);
            pending = undefined;
          }
        }
      });
    if (args.length === 1) {
      const duration = args[0];
      return (stream) => apply(stream, duration);
    }
    return apply(args[0], args[1]);
  },
  paginate: (initial, fn) =>
    makeStream(async function* () {
      let current = initial;
      let guard = 0;
      while (current !== undefined) {
        if (guard++ > 10000) return;
        const step = await runEffect(fn(current));
        if (!step) return;
        let value;
        let next;
        if (Array.isArray(step)) {
          value = step[0];
          next = step[1];
        } else if (step._tag === "Some") {
          const inner = step.value;
          if (Array.isArray(inner)) {
            value = inner[0];
            next = inner[1];
          } else {
            value = inner;
          }
        } else if (step._tag === "None" || step._tag === "Done") {
          return;
        } else {
          value = step;
        }
        if (value !== undefined) yield value;
        if (next && next._tag === "Some") current = next.value;
        else if (next && next._tag === "None") return;
        else current = next;
      }
    }),
  runForEach: function (...args) {
    if (args.length === 1) {
      const fn = args[0];
      return (stream) => streamRunForEach(stream, fn);
    }
    return streamRunForEach(args[0], args[1]);
  },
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
  catchAll: function (...args) {
    const apply = (stream, fn) =>
      makeStream(async function* () {
        try {
          yield* stream;
        } catch (error) {
          const recovered = await runEffect(fn(error));
          if (recovered) yield* recovered;
        }
      });
    if (args.length === 1) {
      const fn = args[0];
      return (stream) => apply(stream, fn);
    }
    return apply(args[0], args[1]);
  },
  catchCause: function (...args) {
    return Stream.catchAll(...args);
  },
  catchAllCause: function (...args) {
    return Stream.catchAll(...args);
  },
  concat: function (...args) {
    const apply = (left, right) =>
      makeStream(async function* () {
        yield* left;
        yield* right;
      });
    if (args.length === 1) {
      const right = args[0];
      return (left) => apply(left, right);
    }
    return apply(args[0], args[1]);
  },
  orDie: (stream) => stream,
  schedule: function (...args) {
    const apply = (stream, options) =>
      makeStream(async function* () {
        const parsed = parseScheduleOptions(options);
        const startedAt = Date.now();
        let passes = 0;
        for (;;) {
          const runStartedAt = Date.now();
          let last;
          for await (const item of stream) {
            last = item;
            yield item;
          }
          passes += 1;
          if (parsed.times !== undefined && passes > parsed.times) break;
          const now = Date.now();
          const delay = parsed.driver.step({
            input: last,
            output: last,
            attempt: passes - 1,
            now,
            startedAt: runStartedAt,
            elapsed: now - startedAt,
          });
          if (delay === null) break;
          await sleepMillis(Math.max(0, delay));
        }
      });
    if (args.length === 1) {
      const options = args[0];
      return (stream) => apply(stream, options);
    }
    return apply(args[0], args[1]);
  },
  repeat: (stream) => Stream.schedule(stream, Schedule.forever),
  toAsyncIterableWith: (stream, _context) => ({
    [Symbol.asyncIterator]() {
      return stream[Symbol.asyncIterator]();
    },
  }),
  run: (stream, sink) => Stream.runDrain(stream),
};

function makeSemaphore(permits) {
  let available = permits;
  const waiters = [];
  const acquire = (n) =>
    new Promise((resolve) => {
      if (available >= n) {
        available -= n;
        resolve();
        return;
      }
      waiters.push({ n, resolve });
    });
  const release = (n) => {
    available += n;
    for (let i = 0; i < waiters.length && available > 0; ) {
      const waiter = waiters[i];
      if (available >= waiter.n) {
        available -= waiter.n;
        waiters.splice(i, 1);
        waiter.resolve();
      } else {
        i += 1;
      }
    }
  };
  const withPermits = (n, effect) =>
    makeEffect(async (ctx) => {
      await acquire(n);
      try {
        return await runEffect(effect, ctx);
      } finally {
        release(n);
      }
    });
  return {
    withPermits: (n) => (effect) => withPermits(n, effect),
    withPermit: (effect) => withPermits(1, effect),
    withPermitsIfAvailable: (n) => (effect) =>
      makeEffect(async (ctx) => {
        if (available < n) return Option.none();
        available -= n;
        try {
          return Option.some(await runEffect(effect, ctx));
        } finally {
          release(n);
        }
      }),
  };
}

const Semaphore = {
  make: (permits) => sync(() => makeSemaphore(permits)),
  makeUnsafe: (permits) => makeSemaphore(permits),
  unsafeMake: (permits) => makeSemaphore(permits),
};

function makeRef(value) {
  let current = value;
  const ref = {
    _tag: "Ref",
    get: () => makeEffect(() => current),
    set: (next) => makeEffect(() => {
      current = next;
    }),
    update: (fn) => makeEffect(() => {
      current = fn(current);
    }),
    modify: (fn) => makeEffect(() => {
      const result = fn(current);
      if (Array.isArray(result)) {
        current = result[1];
        return result[0];
      }
      if (result && typeof result === "object" && "value" in result) {
        if ("next" in result) current = result.next;
        else current = result.value;
        return result;
      }
      current = result;
      return result;
    }),
    unsafeGet: () => current,
    unsafeSet: (next) => {
      current = next;
    },
    unsafeUpdate: (fn) => {
      current = fn(current);
    },
  };
  return ref;
}

const Ref = {
  make: (value) => sync(() => makeRef(value)),
  unsafeMake: (value) => makeRef(value),
  get: (ref) => ref.get(),
  set: (ref, value) => ref.set(value),
  update: (ref, fn) => ref.update(fn),
  modify: (ref, fn) => ref.modify(fn),
};

function makeQueue(max, strategy) {
  const items = [];
  const takers = [];
  let ended = false;
  const offerRaw = (value) => {
    if (ended) return false;
    if (takers.length) {
      takers.shift()({ value, done: false });
      return true;
    }
    if (max !== undefined && items.length >= max) {
      if (strategy === "sliding") items.shift();
      else return false;
    }
    items.push(value);
    return true;
  };
  return {
    _tag: "Queue",
    offer: (value) => sync(() => offerRaw(value)),
    offerUnsafe: (value) => offerRaw(value),
    offerAll: (values) =>
      sync(() => {
        let accepted = true;
        for (const value of values) accepted = offerRaw(value) && accepted;
        return accepted;
      }),
    take: makeEffect(
      () =>
        new Promise((resolve) => {
          if (items.length) {
            resolve(items.shift());
            return;
          }
          if (ended) {
            resolve({ _tag: "Done" });
            return;
          }
          takers.push(resolve);
        }),
    ),
    takeAll: makeEffect(() => items.splice(0)),
    shutdown: () =>
      sync(() => {
        ended = true;
        while (takers.length) takers.shift()({ _tag: "Done" });
      }),
    shutdownUnsafe: () => {
      ended = true;
      while (takers.length) takers.shift()({ _tag: "Done" });
    },
    sizeUnsafe: () => items.length,
    isShutdown: () => ended,
  };
}

const Queue = {
  unbounded: () => sync(() => makeQueue()),
  bounded: (capacity) => sync(() => makeQueue(capacity, "bounded")),
  dropping: (capacity) => sync(() => makeQueue(capacity, "dropping")),
  sliding: (capacity) => sync(() => makeQueue(capacity, "sliding")),
  offer: (queue, value) => queue.offer(value),
  offerUnsafe: (queue, value) => queue.offerUnsafe(value),
  offerAll: (queue, values) => queue.offerAll(values),
  take: (queue) => queue.take,
  takeAll: (queue) => queue.takeAll,
  shutdown: (queue) => queue.shutdown(),
  size: (queue) => sync(() => queue.sizeUnsafe()),
};

const PubSub = {
  unbounded: () => sync(() => {
    const subscribers = new Set();
    return {
      publish: (value) =>
        sync(() => {
          for (const subscriber of subscribers) subscriber.offerUnsafe(value);
          return true;
        }),
      publishUnsafe: (value) => {
        for (const subscriber of subscribers) subscriber.offerUnsafe(value);
      },
      subscribe: () => {
        const queue = makeQueue();
        subscribers.add(queue);
        return queue;
      },
      subsize: () => subscribers.size,
    };
  }),
  bounded: (capacity) => PubSub.unbounded(),
  subscribe: (pubsub) => pubsub.subscribe(),
  publish: (pubsub, value) => pubsub.publish(value),
  publishUnsafe: (pubsub, value) => pubsub.publishUnsafe(value),
};

const SubscriptionRef = {
  make: (value) =>
    sync(() => {
      const ref = makeRef(value);
      const subscribers = new Set();
      return {
        _tag: "SubscriptionRef",
        get value() {
          return ref.unsafeGet();
        },
        changes: makeStream(async function* () {
          const queue = makeQueue();
          subscribers.add(queue);
          try {
            for (;;) {
              const item = await runEffect(queue.take);
              if (item && item._tag === "Done") return;
              yield item;
            }
          } finally {
            subscribers.delete(queue);
          }
        }),
        set: (next) =>
          sync(() => {
            ref.unsafeSet(next);
            for (const subscriber of subscribers) subscriber.offerUnsafe(next);
          }),
        update: (fn) =>
          sync(() => {
            const next = fn(ref.unsafeGet());
            ref.unsafeSet(next);
            for (const subscriber of subscribers) subscriber.offerUnsafe(next);
          }),
      };
    }),
  set: (ref, value) => ref.set(value),
  update: (ref, fn) => ref.update(fn),
  changes: (ref) => ref.changes,
};

function scheduleSpecOf(schedule) {
  if (!schedule || typeof schedule !== "object") return { type: "forever" };
  if (schedule._spec) return schedule._spec;
  if (typeof schedule.recurs === "number") return { type: "recurs", n: schedule.recurs };
  if (schedule.forever) return { type: "forever" };
  if (typeof schedule.during === "number") return { type: "during", durationMs: schedule.during };
  if (schedule.max && typeof schedule.max === "object") {
    const options = schedule.max;
    return { type: "upTo", inner: { type: "forever" }, durationMs: toMillis(options.duration ?? options) };
  }
  if (typeof schedule.delay === "number") {
    return schedule.factor !== undefined
      ? { type: "exponential", baseMs: schedule.delay, factor: schedule.factor }
      : { type: "const", ms: schedule.delay, mode: schedule.spaced ? "spaced" : "fixed" };
  }
  return { type: "forever" };
}

function makeSchedule(spec, extras) {
  const schedule = { _tag: "Schedule", ...(extras || {}), _spec: spec };
  Object.defineProperty(schedule, "pipe", {
    configurable: true,
    enumerable: false,
    value: function (...fns) {
      return fns.reduce((current, fn) => (typeof fn === "function" ? fn(current) : current), schedule);
    },
  });
  return schedule;
}

function wrapSchedule(type, inner, rest) {
  return makeSchedule({ type, inner: scheduleSpecOf(inner), ...(rest || {}) });
}

function scheduleDriver(schedule) {
  const spec = scheduleSpecOf(schedule);
  switch (spec.type) {
    case "const":
      return {
        step(meta) {
          if (spec.mode === "spaced") {
            const elapsed = Math.max(0, meta.now - (meta.startedAt ?? meta.now));
            return Math.max(0, spec.ms - elapsed);
          }
          return spec.ms;
        },
      };
    case "exponential": {
      let attempt = 0;
      return {
        step() {
          const delay = spec.baseMs * Math.pow(spec.factor ?? 2, attempt);
          attempt += 1;
          return delay;
        },
      };
    }
    case "recurs": {
      let remaining = spec.n;
      return {
        step() {
          if (remaining <= 0) return null;
          remaining -= 1;
          return 0;
        },
      };
    }
    case "forever":
      return { step: () => 0 };
    case "during":
      return { step: (meta) => ((meta.elapsed ?? 0) < spec.durationMs ? 0 : null) };
    case "upTo": {
      const inner = scheduleDriverFromSpec(spec.inner);
      return {
        step(meta) {
          if ((meta.elapsed ?? 0) > spec.durationMs) return null;
          return inner.step(meta);
        },
      };
    }
    case "while": {
      const inner = scheduleDriverFromSpec(spec.inner);
      return {
        step(meta) {
          let matches;
          try {
            matches = spec.predicate({
              input: meta.input,
              output: meta.output,
              attempt: meta.attempt,
              now: new Date(meta.now),
              duration: makeDuration(meta.elapsed ?? 0),
            });
          } catch (error) {
            if (isWrappedCause(error)) throw error;
            throw wrapCause("die", error);
          }
          return matches ? inner.step(meta) : null;
        },
      };
    }
    case "modifyDelay": {
      const inner = scheduleDriverFromSpec(spec.inner);
      return {
        step(meta) {
          const delay = inner.step(meta);
          if (delay === null) return null;
          let modified;
          try {
            modified = spec.fn({
              duration: makeDuration(delay),
              input: meta.input,
              output: meta.output,
              error: meta.error,
              attempt: meta.attempt,
              now: new Date(meta.now),
              elapsed: makeDuration(meta.elapsed ?? 0),
            });
          } catch (error) {
            if (isWrappedCause(error)) throw error;
            throw wrapCause("die", error);
          }
          return Math.max(0, toMillis(modified));
        },
      };
    }
    case "jittered": {
      const inner = scheduleDriverFromSpec(spec.inner);
      return {
        step(meta) {
          const delay = inner.step(meta);
          if (delay === null) return null;
          return delay * (0.5 + Math.random());
        },
      };
    }
    case "max": {
      const inners = spec.schedules.map(scheduleDriverFromSpec);
      return {
        step(meta) {
          const delays = inners.map((driver) => driver.step(meta));
          if (delays.some((delay) => delay === null)) return null;
          return Math.max(...delays);
        },
      };
    }
    case "min": {
      const inners = spec.schedules.map(scheduleDriverFromSpec);
      return {
        step(meta) {
          const delays = inners.map((driver) => driver.step(meta));
          const live = delays.filter((delay) => delay !== null);
          return live.length ? Math.min(...live) : null;
        },
      };
    }
    default:
      return { step: () => 0 };
  }
}

function scheduleDriverFromSpec(spec) {
  return scheduleDriver({ _tag: "Schedule", _spec: spec });
}

function isScheduleValue(value) {
  return !!(value && typeof value === "object" && value._tag === "Schedule");
}

function parseScheduleOptions(options) {
  if (!options) return { driver: scheduleDriverFromSpec({ type: "forever" }) };
  if (isScheduleValue(options)) return { driver: scheduleDriver(options) };
  if (typeof options === "object" && options.schedule !== undefined) {
    return {
      driver: scheduleDriver(options.schedule),
      times: options.times,
      while: options.while,
      until: options.until,
    };
  }
  if (typeof options === "object" && ("times" in options || "while" in options || "until" in options)) {
    return {
      driver: scheduleDriverFromSpec({ type: "forever" }),
      times: options.times,
      while: options.while,
      until: options.until,
    };
  }
  return { driver: scheduleDriver(options) };
}

function predicateOrDie(fn, isCauseShape) {
  try {
    return fn();
  } catch (error) {
    if (isWrappedCause(error)) throw error;
    throw wrapCause("die", error);
  }
}

function retryEffect(effect, options) {
  return makeEffect(async (ctx) => {
    const parsed = parseScheduleOptions(options);
    const startedAt = Date.now();
    let retries = 0;
    for (;;) {
      const runStartedAt = Date.now();
      try {
        return await runEffect(effect, ctx);
      } catch (error) {
        const wrapped = asWrappedCause(error);
        if (wrapped.kind !== "fail") throw wrapped;
        if (parsed.times !== undefined && retries >= parsed.times) throw wrapped;
        if (parsed.while) {
          const matches = predicateOrDie(() => parsed.while(wrapped.error));
          if (!matches || typeof matches.then === "function") {
            // `while` predicates are synchronous; a thenable is truthy
            // but awaiting it keeps async predicates honest.
            const resolved = typeof matches === "object" && matches.then ? await matches : matches;
            if (!resolved) throw wrapped;
          }
        }
        const now = Date.now();
        const delay = parsed.driver.step({
          input: wrapped.error,
          output: undefined,
          error: wrapped.error,
          attempt: retries,
          now,
          startedAt: runStartedAt,
          elapsed: now - startedAt,
        });
        if (delay === null) throw wrapped;
        retries += 1;
        await sleepMillis(Math.max(0, delay));
        throwIfInterrupted(ctx);
      }
    }
  });
}

function repeatEffect(effect, options) {
  return makeEffect(async (ctx) => {
    const parsed = parseScheduleOptions(options);
    const startedAt = Date.now();
    let runs = 0;
    for (;;) {
      const runStartedAt = Date.now();
      const value = await runEffect(effect, ctx);
      runs += 1;
      if (parsed.until) {
        let done = predicateOrDie(() => parsed.until(value));
        if (done && typeof done.then === "function") done = await done;
        if (done) return value;
      }
      if (parsed.times !== undefined && runs > parsed.times) return value;
      const now = Date.now();
      const delay = parsed.driver.step({
        input: value,
        output: value,
        attempt: runs - 1,
        now,
        startedAt: runStartedAt,
        elapsed: now - startedAt,
      });
      if (delay === null) return value;
      await sleepMillis(Math.max(0, delay));
      throwIfInterrupted(ctx);
    }
  });
}

function scheduleEffectRun(effect, options) {
  return makeEffect(async (ctx) => {
    const parsed = parseScheduleOptions(options);
    const startedAt = Date.now();
    const outputs = [];
    let runs = 0;
    for (;;) {
      const runStartedAt = Date.now();
      const value = await runEffect(effect, ctx);
      outputs.push(value);
      runs += 1;
      if (parsed.until) {
        let done = predicateOrDie(() => parsed.until(value));
        if (done && typeof done.then === "function") done = await done;
        if (done) break;
      }
      if (parsed.times !== undefined && runs > parsed.times) break;
      const now = Date.now();
      const delay = parsed.driver.step({
        input: value,
        output: value,
        attempt: runs - 1,
        now,
        startedAt: runStartedAt,
        elapsed: now - startedAt,
      });
      if (delay === null) break;
      await sleepMillis(Math.max(0, delay));
      throwIfInterrupted(ctx);
    }
    return outputs;
  });
}

const Schedule = {
  spaced: (duration) =>
    makeSchedule(
      { type: "const", ms: toMillis(duration), mode: "spaced" },
      { delay: toMillis(duration), spaced: true },
    ),
  fixed: (duration) =>
    makeSchedule(
      { type: "const", ms: toMillis(duration), mode: "fixed" },
      { delay: toMillis(duration), spaced: false },
    ),
  exponential: (base, factor = 2) =>
    makeSchedule(
      { type: "exponential", baseMs: toMillis(base), factor },
      { delay: toMillis(base), factor },
    ),
  identity: makeSchedule({ type: "forever" }, { delay: 0 }),
  forever: makeSchedule({ type: "forever" }, { delay: 0, forever: true }),
  recurs: (n) => makeSchedule({ type: "recurs", n }, { recurs: n }),
  during: (duration) =>
    makeSchedule({ type: "during", durationMs: toMillis(duration) }, { during: toMillis(duration) }),
  upTo: function (...args) {
    if (args.length === 1) {
      const options = args[0];
      return (schedule) =>
        wrapSchedule("upTo", schedule, { durationMs: toMillis(options.duration ?? options) });
    }
    return wrapSchedule("upTo", args[0], { durationMs: toMillis(args[1].duration ?? args[1]) });
  },
  while: function (...args) {
    if (args.length === 1) {
      const predicate = args[0];
      return (schedule) => wrapSchedule("while", schedule, { predicate });
    }
    return wrapSchedule("while", args[0], { predicate: args[1] });
  },
  modifyDelay: function (...args) {
    if (args.length === 1) {
      const fn = args[0];
      return (schedule) => wrapSchedule("modifyDelay", schedule, { fn });
    }
    return wrapSchedule("modifyDelay", args[0], { fn: args[1] });
  },
  jittered: function (...args) {
    if (args.length === 0) return (schedule) => wrapSchedule("jittered", schedule, {});
    return wrapSchedule("jittered", args[0], {});
  },
  setInputType: function (...args) {
    if (args.length >= 1 && isScheduleValue(args[0])) return args[0];
    return (schedule) => schedule;
  },
  max: function (...args) {
    const list = args.length === 1 && Array.isArray(args[0]) ? args[0] : args;
    return makeSchedule({ type: "max", schedules: list.map(scheduleSpecOf) });
  },
  min: function (...args) {
    const list = args.length === 1 && Array.isArray(args[0]) ? args[0] : args;
    return makeSchedule({ type: "min", schedules: list.map(scheduleSpecOf) });
  },
  fromDelay: (duration) =>
    makeSchedule(
      { type: "const", ms: toMillis(duration), mode: "fixed" },
      { delay: toMillis(duration) },
    ),
  toStep: (schedule) =>
    makeEffect(() => {
      const driver = scheduleDriver(schedule);
      let attempt = 0;
      let startNow = null;
      let lastNow = null;
      return (nowInput, input) =>
        makeEffect(async () => {
          const now = typeof nowInput === "number" ? nowInput : Date.now();
          if (startNow === null) startNow = now;
          const meta = {
            input,
            output: undefined,
            attempt: attempt++,
            now,
            startedAt: lastNow ?? startNow,
            elapsed: now - startNow,
          };
          const delay = driver.step(meta);
          lastNow = now;
          if (delay === null) throw wrapCause("die", new Error("Schedule exhausted"));
          return [meta, makeDuration(delay)];
        });
    }),
};


const RefArray = {};

// ---------------------------------------------------------------------------
// Schema (pragmatic builder used by plugin definitions)

function cleanFilterMeta(meta) {
  if (!meta || typeof meta !== "object") return null;
  const out = {};
  for (const [key, value] of Object.entries(meta)) {
    if (value !== undefined && typeof value !== "function") out[key] = value;
  }
  return Object.keys(out).length > 0 ? out : null;
}

function makeFilter(fn, meta) {
  const filter = { _tag: "Filter", _filter: typeof fn === "function" ? fn : () => true };
  const cleaned = cleanFilterMeta(meta);
  if (cleaned) filter._meta = cleaned;
  return filter;
}

function normalizeFilter(filter) {
  if (filter && typeof filter._filter === "function") return filter;
  if (typeof filter === "function") return makeFilter(filter);
  return makeFilter(() => true);
}

function runSchemaFilters(schema, value) {
  for (const raw of schema._filters || []) {
    const filter = normalizeFilter(raw);
    const result = filter._filter(value);
    if (result === false) {
      const label = (schema._config && (schema._config.identifier || schema._config.description)) || schema._kind;
      throw new Error("Invalid value for " + label);
    }
    if (typeof result === "string") throw new Error(result);
  }
  return value;
}

function isValueWithinLength(value, n) {
  if (value === undefined || value === null) return true;
  if (typeof value === "string" || Array.isArray(value) || ArrayBuffer.isView(value)) {
    return value.length <= n;
  }
  return true;
}

function isValueAtLeastLength(value, n) {
  if (value === undefined || value === null) return true;
  if (typeof value === "string" || Array.isArray(value) || ArrayBuffer.isView(value)) {
    return value.length >= n;
  }
  return true;
}

const B64_CHARS = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

function base64ToBytes(input) {
  if (typeof input !== "string") throw new Error("Expected base64 string");
  let text = input.replace(/\s+/g, "").replace(/-/g, "+").replace(/_/g, "/");
  if (text.length % 4 === 1) throw new Error("Invalid base64 string");
  const out = [];
  let buffer = 0;
  let bits = 0;
  for (const char of text) {
    if (char === "=") break;
    const index = B64_CHARS.indexOf(char);
    if (index < 0) throw new Error("Invalid base64 string");
    buffer = (buffer << 6) | index;
    bits += 6;
    if (bits >= 8) {
      bits -= 8;
      out.push((buffer >> bits) & 0xff);
    }
  }
  return new Uint8Array(out);
}

function bytesToBase64(bytes) {
  let out = "";
  for (let i = 0; i < bytes.length; i += 3) {
    const a = bytes[i];
    const b = i + 1 < bytes.length ? bytes[i + 1] : 0;
    const c = i + 2 < bytes.length ? bytes[i + 2] : 0;
    out += B64_CHARS[a >> 2];
    out += B64_CHARS[((a & 3) << 4) | (b >> 4)];
    out += i + 1 < bytes.length ? B64_CHARS[((b & 15) << 2) | (c >> 6)] : "=";
    out += i + 2 < bytes.length ? B64_CHARS[c & 63] : "=";
  }
  return out;
}

function cloneSchema(schema, patch) {
  const next = Object.assign({}, schema, patch || {});
  next._config = Object.assign({}, schema._config || {}, (patch && patch._config) || {});
  next._filters = patch && patch._filters ? patch._filters.slice() : (schema._filters || []).slice();
  if (schema._filters && patch && patch._filters) {
    next._filters = [...schema._filters, ...patch._filters];
  }
  if (next._kind === "struct" || next._kind === "structWithRest") {
    next.fields = next._config.fields;
  }
  return next;
}

function makeSchema(kind, config) {
  const schema = {
    _tag: "Schema",
    _kind: kind,
    _config: config || {},
    _filters: [],
    pipe(...fns) {
      return fns.reduce((value, fn) => (typeof fn === "function" ? fn(value) : value), this);
    },
    annotations(...args) {
      if (args.length === 0) return Object.assign({}, this._config || {});
      return this.annotate(...args);
    },
    annotate(...annotations) {
      const merged = Object.assign({}, this._config || {});
      for (const annotation of annotations) {
        if (annotation && typeof annotation === "object") Object.assign(merged, annotation);
      }
      const next = cloneSchema(this, { _config: merged });
      for (const [key, value] of Object.entries(merged)) {
        if (!(key in next)) next[key] = value;
      }
      return next;
    },
    check(...filters) {
      const added = filters.flat(Infinity).filter(Boolean);
      return cloneSchema(this, { _filters: [...(this._filters || []), ...added] });
    },
    make(value) {
      return value;
    },
    decode(value) {
      return decodeSchema(this, value);
    },
    encode(value) {
      return encodeSchema(this, value);
    },
  };
  if (kind === "struct" || kind === "structWithRest") {
    schema.fields = schema._config.fields;
  }
  return schema;
}

function decodeBaseSchema(schema, value) {
  switch (schema._kind) {
    case "unknown":
    case "any":
      return value;
    case "void":
      if (value !== undefined) throw new Error("Expected undefined");
      return undefined;
    case "string":
      if (typeof value !== "string") throw new Error("Expected string");
      return value;
    case "trim":
      if (typeof value !== "string") throw new Error("Expected string");
      return value.trim();
    case "number":
      if (typeof value !== "number" || !Number.isFinite(value)) throw new Error("Expected number");
      return value;
    case "int":
      if (typeof value !== "number" || !Number.isInteger(value)) throw new Error("Expected integer");
      return value;
    case "boolean":
      if (typeof value !== "boolean") throw new Error("Expected boolean");
      return value;
    case "literal":
      if (value !== schema._config.value) throw new Error("Expected literal " + String(schema._config.value));
      return value;
    case "literals":
      if (!schema._config.values.includes(value)) throw new Error("Expected one of " + schema._config.values.join(", "));
      return value;
    case "array": {
      if (!Array.isArray(value)) throw new Error("Expected array");
      return value.map((item) => decodeSchema(schema._config.item, item));
    }
    case "tuple": {
      if (!Array.isArray(value)) throw new Error("Expected tuple");
      const items = schema._config.items || [];
      const out = [];
      for (let i = 0; i < items.length; i += 1) {
        out.push(decodeSchema(items[i], value[i]));
      }
      return out;
    }
    case "struct": {
      if (!value || typeof value !== "object" || Array.isArray(value)) throw new Error("Expected object");
      const out = {};
      for (const [key, field] of Object.entries(schema._config.fields || {})) {
        const present = value[key] !== undefined;
        if (!present) {
          const decoded = decodeSchema(field, undefined);
          if (decoded !== undefined) out[key] = decoded;
          continue;
        }
        out[key] = decodeSchema(field, value[key]);
      }
      return out;
    }
    case "structWithRest": {
      if (!value || typeof value !== "object" || Array.isArray(value)) throw new Error("Expected object");
      const fields = schema._config.fields || {};
      const out = {};
      for (const [key, field] of Object.entries(fields)) {
        const present = value[key] !== undefined;
        if (!present) {
          const decoded = decodeSchema(field, undefined);
          if (decoded !== undefined) out[key] = decoded;
          continue;
        }
        out[key] = decodeSchema(field, value[key]);
      }
      const rest = schema._config.rest || [];
      for (const key of Object.keys(value)) {
        if (Object.prototype.hasOwnProperty.call(fields, key)) continue;
        let handled = false;
        for (const record of rest) {
          if (!record || record._kind !== "record") continue;
          let decodedKey;
          try {
            decodedKey = decodeSchema(record._config.key, key);
          } catch (error) {
            if (record._config.key && (record._config.key._filters || []).length) throw error;
            continue;
          }
          out[decodedKey] = decodeSchema(record._config.value, value[key]);
          handled = true;
          break;
        }
        if (!handled) {
          if (rest.length === 0) continue;
          throw new Error("Unexpected key: " + key);
        }
      }
      return out;
    }
    case "record": {
      if (!value || typeof value !== "object" || Array.isArray(value)) throw new Error("Expected record");
      const out = {};
      for (const [key, item] of Object.entries(value)) {
        const decodedKey = schema._config.key ? decodeSchema(schema._config.key, key) : key;
        out[decodedKey] = decodeSchema(schema._config.value, item);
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
    case "field": {
      const config = schema._config || {};
      if (value === undefined) {
        if (config.optional) {
          if (config.defaultValue !== undefined) {
            return typeof config.defaultValue === "function" ? config.defaultValue() : config.defaultValue;
          }
          return undefined;
        }
        if (config.defaultValue !== undefined) {
          return typeof config.defaultValue === "function" ? config.defaultValue() : config.defaultValue;
        }
        if (config.item) return decodeSchema(config.item, value);
        return value;
      }
      return config.item ? decodeSchema(config.item, value) : value;
    }
    case "jsonObject":
      if (!value || typeof value !== "object" || Array.isArray(value)) {
        throw new Error("Expected JSON object");
      }
      return value;
    case "fromJsonString": {
      if (typeof value !== "string") throw new Error("Expected JSON string");
      let parsed;
      try {
        parsed = JSON.parse(value);
      } catch (error) {
        throw new Error("Invalid JSON: " + (error && error.message ? error.message : String(error)));
      }
      return schema._config.item ? decodeSchema(schema._config.item, parsed) : parsed;
    }
    case "base64": {
      if (value instanceof Uint8Array) return value;
      if (typeof value !== "string") throw new Error("Expected base64 string");
      return base64ToBytes(value);
    }
    case "nullable": {
      if (value === null) return null;
      return decodeSchema(schema._config.item, value);
    }
    default:
      return value;
  }
}

function decodeSchema(schema, value) {
  if (typeof schema === "function") return schema(value);
  if (!schema || !schema._kind) return value;
  const decoded = decodeBaseSchema(schema, value);
  return runSchemaFilters(schema, decoded);
}

function encodeSchema(schema, value) {
  if (!schema || !schema._kind || typeof schema._kind !== "string") return value;
  switch (schema._kind) {
    case "trim":
      return typeof value === "string" ? value.trim() : value;
    case "array":
      return Array.isArray(value) ? value.map((item) => encodeSchema(schema._config.item, item)) : value;
    case "tuple":
      return Array.isArray(value)
        ? (schema._config.items || []).map((item, index) => encodeSchema(item, value[index]))
        : value;
    case "struct":
    case "structWithRest": {
      if (!value || typeof value !== "object") return value;
      const out = {};
      for (const [key, field] of Object.entries(schema._config.fields || {})) {
        if (value[key] !== undefined) out[key] = encodeSchema(field, value[key]);
      }
      if (schema._kind === "structWithRest") {
        const rest = (schema._config.rest || []).find((record) => record && record._kind === "record");
        if (rest) {
          for (const [key, item] of Object.entries(value)) {
            if (Object.prototype.hasOwnProperty.call(schema._config.fields || {}, key)) continue;
            out[key] = encodeSchema(rest._config.value, item);
          }
        }
      }
      return out;
    }
    case "record": {
      if (!value || typeof value !== "object") return value;
      const out = {};
      for (const [key, item] of Object.entries(value)) {
        out[key] = encodeSchema(schema._config.value, item);
      }
      return out;
    }
    case "field":
      return value === undefined ? undefined : schema._config.item ? encodeSchema(schema._config.item, value) : value;
    case "fromJsonString": {
      const encoded = schema._config.item ? encodeSchema(schema._config.item, value) : value;
      return JSON.stringify(encoded);
    }
    case "base64":
      if (value instanceof Uint8Array) return bytesToBase64(value);
      if (Array.isArray(value)) return bytesToBase64(new Uint8Array(value));
      return value;
    default:
      return value;
  }
}

function schemaFieldIsOptional(field) {
  if (!field || typeof field !== "object" || field._tag !== "Schema" || field._kind !== "field") {
    return false;
  }
  const config = field._config || {};
  return !!config.optional || config.required === false || config.defaultValue !== undefined;
}

function applySchemaFilterMetaToJson(out, filter, kind) {
  if (!filter || typeof filter !== "object") return out;
  const meta = filter._meta;
  if (!meta || typeof meta !== "object") return out;
  const outType = typeof out.type === "string" ? out.type : undefined;
  const arrayLike = outType === "array" || kind === "array" || kind === "tuple";
  const stringLike = outType === "string" || (outType === undefined && !arrayLike);
  const numericContext = outType === "number" || outType === "integer" || outType === undefined;
  if (meta.nonEmpty === true) {
    if (arrayLike) {
      if (!(typeof out.minItems === "number" && out.minItems >= 1)) out.minItems = 1;
    } else if (stringLike) {
      if (!(typeof out.minLength === "number" && out.minLength >= 1)) out.minLength = 1;
    }
  }
  if (typeof meta.minLength === "number" && Number.isFinite(meta.minLength)) {
    if (arrayLike) out.minItems = meta.minLength;
    else out.minLength = meta.minLength;
  }
  if (typeof meta.maxLength === "number" && Number.isFinite(meta.maxLength)) {
    if (arrayLike) out.maxItems = meta.maxLength;
    else out.maxLength = meta.maxLength;
  }
  if (typeof meta.minItems === "number" && Number.isFinite(meta.minItems)) out.minItems = meta.minItems;
  if (typeof meta.maxItems === "number" && Number.isFinite(meta.maxItems)) out.maxItems = meta.maxItems;
  if (typeof meta.pattern === "string" && (outType === "string" || outType === undefined)) {
    out.pattern = meta.pattern;
  }
  if (numericContext) {
    for (const key of ["minimum", "maximum", "exclusiveMinimum", "exclusiveMaximum"]) {
      if (typeof meta[key] === "number" && Number.isFinite(meta[key])) out[key] = meta[key];
    }
  }
  return out;
}

function applySchemaAnnotationsToJson(schema, out) {
  const config = (schema && schema._config) || {};
  if (typeof config.description === "string") out.description = config.description;
  if (config.identifier !== undefined && config.identifier !== null && typeof config.identifier !== "function") {
    out.title = String(config.identifier);
  }
  if (config.defaultValue !== undefined && typeof config.defaultValue !== "function") out.default = config.defaultValue;
  if (config.default !== undefined && typeof config.default !== "function") out.default = config.default;
  return out;
}

function convertSchemaBaseToJson(schema, kind, seen) {
  const config = schema._config || {};
  switch (kind) {
    case "string":
    case "trim":
    case "fromJsonString":
      return { type: "string" };
    case "base64":
      return { type: "string", contentEncoding: "base64" };
    case "number":
      return { type: "number" };
    case "int":
      return { type: "integer" };
    case "boolean":
      return { type: "boolean" };
    case "unknown":
    case "any":
    case "json":
      return {};
    case "jsonObject":
      return { type: "object" };
    case "void":
      return { type: "null" };
    case "literal": {
      const value = config.value;
      if (value === null) return { type: "null" };
      if (value === undefined) return {};
      return { const: value };
    }
    case "literals": {
      const values = Array.isArray(config.values) ? config.values : [];
      return { enum: values.map((value) => (value === undefined ? null : value)) };
    }
    case "array":
      return { type: "array", items: convertSchemaToJson(config.item, seen) };
    case "tuple": {
      const items = Array.isArray(config.items) ? config.items : [];
      return {
        type: "array",
        prefixItems: items.map((item) => convertSchemaToJson(item, seen)),
        minItems: items.length,
      };
    }
    case "struct":
    case "structWithRest": {
      const fields = config.fields || {};
      const properties = {};
      const required = [];
      for (const [key, field] of Object.entries(fields)) {
        properties[key] = field === undefined ? {} : convertSchemaToJson(field, seen);
        if (!schemaFieldIsOptional(field)) required.push(key);
      }
      const out = {
        type: "object",
        properties,
        required,
        additionalProperties: false,
      };
      if (kind === "structWithRest") {
        const rest = Array.isArray(config.rest) ? config.rest : [];
        const record = rest.find(
          (candidate) => candidate && typeof candidate === "object" && candidate._kind === "record",
        );
        out.additionalProperties =
          record && record._config && record._config.value !== undefined
            ? convertSchemaToJson(record._config.value, seen)
            : true;
      }
      return out;
    }
    case "record":
      return {
        type: "object",
        additionalProperties:
          config.value !== undefined ? convertSchemaToJson(config.value, seen) : {},
      };
    case "nullable":
      return { anyOf: [convertSchemaToJson(config.item, seen), { type: "null" }] };
    case "union": {
      const options = Array.isArray(config.options) ? config.options : [];
      return { anyOf: options.map((option) => convertSchemaToJson(option, seen)) };
    }
    case "field":
      return config.item !== undefined ? convertSchemaToJson(config.item, seen) : {};
    default:
      return {};
  }
}

function convertSchemaToJson(schema, seen) {
  if (!schema || typeof schema !== "object" || Array.isArray(schema)) return {};
  const kind = typeof schema._kind === "string" ? schema._kind : null;
  if (!kind) return Object.assign({}, schema);
  if (seen.has(schema)) return {};
  seen.add(schema);
  try {
    const out = convertSchemaBaseToJson(schema, kind, seen);
    for (const filter of schema._filters || []) {
      applySchemaFilterMetaToJson(out, filter, kind);
    }
    applySchemaAnnotationsToJson(schema, out);
    return out;
  } finally {
    seen.delete(schema);
  }
}

function schemaToJsonSchema(schema) {
  return convertSchemaToJson(schema, new WeakSet());
}

const Schema = {
  String: makeSchema("string"),
  NonEmptyString: makeSchema("string").check(
    makeFilter(
      (value) => (typeof value === "string" && value.length > 0) || "Expected non-empty string",
      { minLength: 1 },
    ),
  ),
  Trim: makeSchema("trim"),
  Number: makeSchema("number"),
  Int: makeSchema("int"),
  Finite: makeSchema("number"),
  Boolean: makeSchema("boolean"),
  Unknown: makeSchema("unknown"),
  Any: makeSchema("unknown"),
  Json: makeSchema("unknown"),
  JsonObject: makeSchema("jsonObject"),
  Void: makeSchema("void"),
  Null: makeSchema("literal", { value: null }),
  Defect: makeSchema("unknown"),
  Top: makeSchema("unknown"),
  NullOr: (item) => makeSchema("nullable", { item }),
  NullishOr: (item) =>
    makeSchema("union", {
      options: [item, makeSchema("literal", { value: null }), makeSchema("literal", { value: undefined })],
    }),
  Literal: (value) => makeSchema("literal", { value }),
  Literals: (values) => makeSchema("literals", { values }),
  Union: (...options) =>
    makeSchema("union", { options: Array.isArray(options[0]) ? options[0] : options }),
  Struct: (fields) => makeSchema("struct", { fields: fields || {} }),
  StructWithRest: (struct, rest) =>
    makeSchema("structWithRest", {
      fields: (struct && struct._config && struct._config.fields) || (struct && struct.fields) || {},
      rest: Array.isArray(rest) ? rest : [rest],
    }),
  Array: (item) => makeSchema("array", { item }),
  Tuple: (items) => makeSchema("tuple", { items: Array.isArray(items) ? items : [items] }),
  Record: (key, value) => {
    if (key && typeof key === "object" && !key._kind && value === undefined && "key" in key) {
      return makeSchema("record", { key: key.key, value: key.value });
    }
    return makeSchema("record", {
      key: key && key._kind ? key : makeSchema("string"),
      value: value && value._kind ? value : makeSchema("unknown"),
    });
  },
  optional: (item) => makeSchema("field", { item, optional: true }),
  optionalKey: (item) => makeSchema("field", { item, optional: true }),
  withDefault: (item, defaultValue) =>
    makeSchema("field", { item, optional: true, defaultValue }),
  field: (options) => makeSchema("field", options || {}),
  fromJsonString: (item) => makeSchema("fromJsonString", { item }),
  parseJson: (item) => makeSchema("fromJsonString", { item }),
  Uint8ArrayFromBase64: makeSchema("base64"),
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
      return Option.some(decodeSchema(schema, value));
    } catch {
      return Option.none();
    }
  },
  decodeUnknownEffect: (schema) => (value) =>
    makeEffect(async () => {
      try {
        return decodeSchema(schema, value);
      } catch (error) {
        throw error;
      }
    }),
  decodeUnknownResult: (schema) => (value) => {
    try {
      return Result.succeed(decodeSchema(schema, value));
    } catch (error) {
      return Result.fail(error);
    }
  },
  decodeUnknown: (schema) => (value) => {
    try {
      return Option.some(decodeSchema(schema, value));
    } catch {
      return Option.none();
    }
  },
  decodeSync: (schema) => (value) => decodeSchema(schema, value),
  decodeEffect: (schema) => (value) =>
    makeEffect(async () => decodeSchema(schema, value)),
  decode: (schema) => (value) => makeEffect(async () => decodeSchema(schema, value)),
  encodeSync: (schema) => (value) => encodeSchema(schema, value),
  encodeEffect: (schema) => (value) => makeEffect(async () => encodeSchema(schema, value)),
  encode: (schema) => (value) => makeEffect(async () => encodeSchema(schema, value)),
  encodeUnknownSync: (schema) => (value) => encodeSchema(schema, value),
  encodeUnknownEffect: (schema) => (value) =>
    makeEffect(async () => encodeSchema(schema, value)),
  encodeUnknown: (schema) => (value) => encodeSchema(schema, value),
  toTaggedUnion: (_tag) => (schema) => schema,
  toType: (schema) => schema,
  brand: (_tag) => (schema) => cloneSchema(schema, {}),
  make: (_value) => makeSchema("unknown"),
  declare: (_guard) => makeSchema("unknown"),
  TaggedError: function (...args) {
    const build = (tag, fields) => {
      class TaggedError extends Error {
        constructor(input) {
          const values = input || {};
          const messageValue =
            values.message !== undefined
              ? String(values.message)
              : fields && fields.message && fields.message._config && fields.message._config.defaultValue !== undefined
                ? String(fields.message._config.defaultValue)
                : tag;
          super(messageValue);
          this._tag = tag;
          this.name = tag;
          for (const [key, field] of Object.entries(fields || {})) {
            if (key in values) this[key] = values[key];
            else if (field && field._config && field._config.defaultValue !== undefined) {
              this[key] =
                typeof field._config.defaultValue === "function"
                  ? field._config.defaultValue()
                  : field._config.defaultValue;
            }
          }
          for (const [key, value] of Object.entries(values)) {
            if (key !== "message") this[key] = value;
          }
        }
      }
      TaggedError._tag = tag;
      return TaggedError;
    };
    if (args.length === 0) return (tag, fields) => build(tag, fields);
    if (typeof args[0] === "string") {
      const tag = args[0];
      return (fields) => build(tag, fields);
    }
    return (tag, fields) => build(tag || (args[0] && args[0]._tag) || "TaggedError", fields);
  },
  TaggedStruct: (tag, fields) =>
    makeSchema("struct", {
      fields: { _tag: makeSchema("literal", { value: tag }), ...(fields || {}) },
    }),
  makeFilter,
  isPattern: (regex) => {
    const source = regex && typeof regex.source === "string" ? regex.source : String(regex);
    return makeFilter(
      (value) => {
        if (typeof value !== "string") return true;
        regex.lastIndex = 0;
        return regex.test(value) || "Expected string matching " + String(regex);
      },
      { pattern: source },
    );
  },
  isMaxLength: (n) =>
    makeFilter((value) => isValueWithinLength(value, n) || "Expected length at most " + n, { maxLength: n }),
  isMinLength: (n) =>
    makeFilter((value) => isValueAtLeastLength(value, n) || "Expected length at least " + n, { minLength: n }),
  isBetween: function (options, explicitMaximum) {
    const minimum = typeof options === "number" ? options : options && options.minimum;
    const maximum = typeof options === "number" ? explicitMaximum : options && options.maximum;
    const meta = {};
    if (minimum !== undefined) meta.minimum = minimum;
    if (maximum !== undefined) meta.maximum = maximum;
    return makeFilter((value) => {
      if (typeof value !== "number") return true;
      if (minimum !== undefined && value < minimum) return "Expected value >= " + minimum;
      if (maximum !== undefined && value > maximum) return "Expected value <= " + maximum;
      return true;
    }, meta);
  },
  isGreaterThan: (minimum) =>
    makeFilter(
      (value) => typeof value !== "number" || value > minimum || "Expected value > " + minimum,
      { exclusiveMinimum: minimum },
    ),
  isGreaterThanOrEqualTo: (minimum) =>
    makeFilter(
      (value) => typeof value !== "number" || value >= minimum || "Expected value >= " + minimum,
      { minimum },
    ),
  isLessThan: (maximum) =>
    makeFilter(
      (value) => typeof value !== "number" || value < maximum || "Expected value < " + maximum,
      { exclusiveMaximum: maximum },
    ),
  isLessThanOrEqualTo: (maximum) =>
    makeFilter(
      (value) => typeof value !== "number" || value <= maximum || "Expected value <= " + maximum,
      { maximum },
    ),
  isNonEmpty: () =>
    makeFilter(
      (value) => {
        if (typeof value === "string" || Array.isArray(value)) return value.length > 0 || "Expected non-empty value";
        return true;
      },
      { nonEmpty: true },
    ),
};

Schema.Schema = { Type: null, Encoded: null };
Schema.Codec = { Type: null, Encoded: null };
Schema.Decoder = { Type: null };
Schema.Encoder = { Type: null };
Schema.SchemaError = class SchemaError extends Error {};
Schema.SchemaIssue = { InvalidValue: class InvalidValue extends Error {} };
Schema.toJsonSchema = schemaToJsonSchema;

const SchemaAST = {};
SchemaAST.isAST = () => false;

const SchemaGetter = {
  transform: (fn) => ({ _tag: "Getter", transform: fn }),
  transformEffect: (fn) => ({ _tag: "Getter", transformEffect: fn }),
  required: () => ({ _tag: "Getter" }),
  optional: () => ({ _tag: "Getter" }),
};
const SchemaIssue = {
  InvalidValue: class InvalidValue extends Error {},
};

// ---------------------------------------------------------------------------
// Misc exports

const ExitCodes = {};
const Clock = {
  currentTimeMillisUnsafe: () => Date.now(),
  currentTimeMillis: sync(() => Date.now()),
  sleep: Effect.sleep,
};

const DateTime = {
  nowUnsafe: () => new Date(),
  now: sync(() => new Date()),
  make: (input) => new Date(input),
  unsafeMake: (input) => new Date(input),
  toDate: (value) => (value instanceof Date ? value : new Date(value)),
  toMillis: (value) => (value instanceof Date ? value.getTime() : new Date(value).getTime()),
  formatIso: (value) => (value instanceof Date ? value : new Date(value)).toISOString(),
};

const Random = {
  next: sync(() => Math.random()),
  nextIntUnsafe: (min, max) => Math.floor(Math.random() * (max - min)) + min,
  nextIntBetween: (min, max) => sync(() => Math.floor(Math.random() * (max - min)) + min),
  nextDouble: sync(() => Math.random()),
  shuffle: (items) => sync(() => [...items].sort(() => Math.random() - 0.5)),
};

const Redacted = {
  make: (value) => ({ _tag: "Redacted", value }),
  value: (redacted) => (redacted && redacted.value !== undefined ? redacted.value : redacted),
  isRedacted: (value) => !!(value && value._tag === "Redacted"),
};

const Predicate = {
  isString: (value) => typeof value === "string",
  isNumber: (value) => typeof value === "number",
  isBoolean: (value) => typeof value === "boolean",
  isObject: (value) => !!value && typeof value === "object",
  isRecord: (value) => !!value && typeof value === "object" && !Array.isArray(value),
  isArray: (value) => Array.isArray(value),
  isFunction: (value) => typeof value === "function",
  isUndefined: (value) => value === undefined,
  isNull: (value) => value === null,
  isBigInt: (value) => typeof value === "bigint",
  isDate: (value) => value instanceof Date,
  isUint8Array: (value) => value instanceof Uint8Array,
  isPromise: (value) => !!value && typeof value.then === "function",
  isIterable: (value) => !!value && typeof value[Symbol.iterator] === "function",
  isTagged: (value) => !!(value && typeof value._tag === "string"),
  isTruthy: (value) => !!value,
  isFalsy: (value) => !value,
  isNot: (predicate) => (value) => !predicate(value),
  and: (...predicates) => (value) => predicates.every((predicate) => predicate(value)),
  or: (...predicates) => (value) => predicates.some((predicate) => predicate(value)),
  struct: (fields) => (value) =>
    !!value && typeof value === "object" && Object.entries(fields).every(([key, predicate]) => predicate(value[key])),
  tuple: () => () => true,
};

const Equal = {
  equals: (a, b) => JSON.stringify(a) === JSON.stringify(b),
  equivalence: () => (a, b) => a === b,
  structural: () => (a, b) => JSON.stringify(a) === JSON.stringify(b),
};

const Struct = {
  omit: (object, keys) => {
    const out = { ...object };
    for (const key of keys || []) delete out[key];
    return out;
  },
  pick: (object, keys) => {
    const out = {};
    for (const key of keys || []) if (key in object) out[key] = object[key];
    return out;
  },
  assign: (...objects) => Object.assign({}, ...objects),
  mapKeys: (object, fn) => {
    const out = {};
    for (const [key, value] of Object.entries(object || {})) out[fn(key)] = value;
    return out;
  },
};

const Data = {
  struct: (value) => ({ ...value }),
  tagged: (tag, value) => ({ _tag: tag, ...value }),
  tuple: (...args) => args,
  array: (value) => [...value],
  record: (value) => ({ ...value }),
};

const Types = {};

const StreamHelpers = {};
const Sink = {
  drain: makeEffect(async () => {
    for await (const _item of []) {
      // empty sink
    }
  }),
  forEach: (fn) => makeEffect(async () => {
    for await (const item of []) await runEffect(fn(item));
  }),
  collect: makeStream(async function* () {}),
};

const FiberHandle = {
  make: () => makeEffect(() => {
    let current = null;
    return {
      set: (fiber) => sync(() => {
        current = fiber;
        return fiber;
      }),
      get:sync(() => current),
      clear: sync(() => {
        current = null;
      }),
      interrupt: sync(() => {
        if (current) runEffect(current.interrupt());
      }),
    };
  }),
  unsafeMake: () => null,
};

const FiberMap = {
  make: () => sync(() => {
    const map = new Map();
    return {
      set: (key, fiber) => sync(() => {
        map.set(key, fiber);
      }),
      get: (key) => map.get(key),
      remove: (key) => sync(() => {
        const fiber = map.get(key);
        map.delete(key);
        return fiber;
      }),
      clear: sync(() => {
        for (const fiber of map.values()) runEffect(fiber.interrupt());
        map.clear();
      }),
      size: () => map.size,
    };
  }),
  unsafeMake: () => new Map(),
};

const FiberSet = {
  make: () => sync(() => {
    const set = new Set();
    return {
      add: (fiber) => sync(() => {
        set.add(fiber);
      }),
      clear: sync(() => {
        for (const fiber of set) runEffect(fiber.interrupt());
        set.clear();
      }),
      size: () => set.size,
    };
  }),
  unsafeMake: () => new Set(),
};

const JsonSchema = {
  fromAST: (schema) => schema,
  toSchema: (schema) => schema,
};

const PlatformError = {
  isPlatformError: (value) => !!value && typeof value === "object" && !!value.reason,
};

const root = {
  Effect,
  Context,
  Layer,
  Schema,
  SchemaAST,
  SchemaGetter,
  SchemaIssue,
  Stream,
  Sink,
  Scope,
  Cause,
  Deferred,
  Duration,
  Option,
  Either,
  Result,
  Exit,
  Fiber,
  FiberHandle,
  FiberMap,
  FiberSet,
  Semaphore,
  Ref,
  Queue,
  PubSub,
  SubscriptionRef,
  Schedule,
  Clock,
  DateTime,
  Random,
  Redacted,
  Predicate,
  Equal,
  Struct,
  Data,
  Types,
  JsonSchema,
  PlatformError,
  ExitCodes,
  StreamHelpers,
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
  SchemaGetter,
  SchemaIssue,
  Stream,
  Sink,
  Scope,
  Cause,
  Deferred,
  Duration,
  Option,
  Either,
  Result,
  Exit,
  Fiber,
  FiberHandle,
  FiberMap,
  FiberSet,
  Semaphore,
  Ref,
  Queue,
  PubSub,
  SubscriptionRef,
  Schedule,
  Clock,
  DateTime,
  Random,
  Redacted,
  Predicate,
  Equal,
  Struct,
  Data,
  Types,
  JsonSchema,
  PlatformError,
  ExitCodes,
  StreamHelpers,
};

globalThis.__starkSchemaToJsonSchema = schemaToJsonSchema;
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
  return runFinalizers(scope, { _tag: "Success", value: undefined });
};
