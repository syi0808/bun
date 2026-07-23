// Synchronous `module.registerHooks()` resolve hook support. This uses Bun's
// same-realm runtime plugin resolver, which invokes callbacks synchronously on
// the JSC thread. Load hooks are retained for API compatibility but are not
// invoked yet.
const { validateFunction } = require("internal/validators");
const { Buffer } = require("node:buffer");
const { fileURLToPath, pathToFileURL } = require("node:url");

const ObjectFreeze = Object.freeze;
const ArrayPrototypePush = Array.prototype.push;
const ArrayPrototypeSplice = Array.prototype.splice;
const ArrayPrototypeIndexOf = Array.prototype.indexOf;
const StringPrototypeIndexOf = String.prototype.indexOf;
const StringPrototypeSlice = String.prototype.slice;
const StringPrototypeEndsWith = String.prototype.endsWith;
const StringPrototypeStartsWith = String.prototype.startsWith;
const decodeURIComponent_ = decodeURIComponent;
const resolveHookNamespace = "node-module-hooks";
const resolveHooks: ModuleHooks[] = [];
const nextResolveResult = ObjectFreeze({ __proto__: null });
let resolvePluginInstalled = false;

function importerToParentURL(importer: string): string | undefined {
  if (!importer) {
    return undefined;
  }
  const isWindowsAbsolutePath =
    importer.length > 2 && importer[1] === ":" && (importer[2] === "/" || importer[2] === "\\");
  if (importer[0] !== "/" && !isWindowsAbsolutePath) {
    return importer;
  }
  return pathToFileURL(importer).href;
}

function runResolveHooks({ path: specifier, importer }) {
  if (resolveHooks.length === 0) {
    return undefined;
  }

  const context = {
    __proto__: null,
    parentURL: importerToParentURL(importer),
    importAttributes: { __proto__: null },
    conditions: ["bun", "node", "import"],
  };

  function run(index: number, currentSpecifier: string, currentContext) {
    if (index < 0) {
      return nextResolveResult;
    }

    const registered = resolveHooks[index];
    let nextResolveCalled = false;
    const nextResolve = (nextSpecifier = currentSpecifier, nextContext = currentContext) => {
      nextResolveCalled = true;
      return run(index - 1, nextSpecifier, nextContext);
    };
    const result = registered.resolve!.$call(undefined, currentSpecifier, currentContext, nextResolve);

    if (result === nextResolveResult) {
      return result;
    }
    if (result === null || typeof result !== "object") {
      throw new TypeError('Expected the "resolve" hook to return an object');
    }
    if (typeof result.url !== "string") {
      throw new TypeError('Expected the "resolve" hook to return a URL string in the "url" property');
    }
    if (!nextResolveCalled && result.shortCircuit !== true) {
      throw new TypeError('Expected the "resolve" hook to return true in the "shortCircuit" property');
    }
    return result;
  }

  const result = run(resolveHooks.length - 1, specifier, context);
  if (result === nextResolveResult) {
    return undefined;
  }

  const { url } = result;
  if (StringPrototypeStartsWith.$call(url, "data:")) {
    return { path: url, namespace: resolveHookNamespace };
  }
  if (StringPrototypeStartsWith.$call(url, "file:")) {
    return { path: fileURLToPath(url) };
  }
  return { path: url };
}

function loadResolvedDataURL({ path: url }) {
  const comma = StringPrototypeIndexOf.$call(url, ",");
  if (comma === -1) {
    throw new TypeError("Invalid data URL returned by the resolve hook");
  }

  const metadata = StringPrototypeSlice.$call(url, 5, comma);
  const encodedSource = StringPrototypeSlice.$call(url, comma + 1);
  const source = StringPrototypeEndsWith.$call(metadata, ";base64")
    ? Buffer.from(encodedSource, "base64").toString()
    : decodeURIComponent_(encodedSource);
  return { contents: source, loader: "js" };
}

function installResolvePlugin() {
  if (resolvePluginInstalled) {
    return;
  }
  resolvePluginInstalled = true;
  require("bun").plugin({
    name: "node-module-register-hooks",
    setup(build) {
      build.onResolve({ filter: /.*/ }, runResolveHooks);
      build.onLoad({ filter: /.*/, namespace: resolveHookNamespace }, loadResolvedDataURL);
    },
  });
}

class ModuleHooks {
  resolve: Function | undefined = undefined;
  load: Function | undefined = undefined;

  constructor(resolve, load) {
    this.resolve = resolve;
    this.load = load;
    if (resolve) {
      ArrayPrototypePush.$call(resolveHooks, this);
      installResolvePlugin();
    }
    ObjectFreeze(this);
  }

  deregister() {
    const index = ArrayPrototypeIndexOf.$call(resolveHooks, this);
    if (index !== -1) {
      ArrayPrototypeSplice.$call(resolveHooks, index, 1);
    }
  }
}

// https://github.com/nodejs/node/blob/v26.3.0/lib/internal/modules/customization_hooks.js
function registerHooks(hooks) {
  const { resolve, load } = hooks;
  if (resolve) {
    validateFunction(resolve, "hooks.resolve");
  }
  if (load) {
    validateFunction(load, "hooks.load");
  }
  return new ModuleHooks(resolve, load);
}

export default { registerHooks };
