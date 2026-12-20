/// <reference types="vite/client" />

import { AsyncLocalStorage } from "node:async_hooks";
import { version } from "convex";
import {
  ActionBuilder,
  ApiFromModules,
  DataModelFromSchemaDefinition,
  DefaultFunctionArgs,
  FilterApi,
  FunctionReference,
  FunctionReference_future,
  FunctionReturnType,
  GenericActionCtx,
  GenericDataModel,
  GenericMutationCtx,
  GenericQueryCtx,
  GenericSchema,
  HttpRouter,
  MutationBuilder,
  OptionalRestArgs,
  PublicHttpAction,
  QueryBuilder,
  RegisteredAction,
  RegisteredMutation,
  RegisteredQuery,
  RequestMetadata,
  SchemaDefinition,
  UserIdentity,
  actionGeneric,
  anyApi,
  componentsGeneric,
  filterApi,
  getFunctionAddress,
  httpActionGeneric,
  internalActionGeneric,
  internalMutationGeneric,
  internalQueryGeneric,
  makeFunctionReference,
  mutationGeneric,
  queryGeneric,
} from "convex/server";
import {
  Base64,
  CommitTsPlaceholder,
  GenericId,
  JSONValue,
  Value,
  convexToJson,
  jsonToConvex,
} from "convex/values";
import type { TransactionMetrics } from "./transactionMetrics.js";

type RustConvexCall = (op: string, payloadJson: string) => string;

type RustEnvelope<T> =
  | { ok: true; value: T }
  | { ok: false; error: { name: string; message: string } };

function callRust<T = unknown>(
  op: string,
  payload: Record<string, unknown>,
): T {
  const fn = (globalThis as { __ttConvexCall?: RustConvexCall }).__ttConvexCall;
  if (typeof fn !== "function") {
    throw new Error(
      `convex-test native Rust engine binding \`globalThis.__ttConvexCall\` is missing (op: "${op}"). ` +
        `Ensure the Rust test runtime (convex-test-core) is loaded.`,
    );
  }
  const raw = fn(op, JSON.stringify(payload));
  const envelope = JSON.parse(raw) as RustEnvelope<T>;
  if (!envelope.ok) {
    const err = new Error(envelope.error.message);
    if (envelope.error.name && envelope.error.name !== "Error") {
      err.name = envelope.error.name;
    }
    throw err;
  }
  return envelope.value;
}

const instanceCleanupRegistry =
  typeof FinalizationRegistry !== "undefined"
    ? new FinalizationRegistry<number>((handleId) => {
        const fn = (globalThis as { __ttConvexCall?: RustConvexCall })
          .__ttConvexCall;
        if (typeof fn === "function") {
          try {
            fn("destroyInstance", JSON.stringify({ handleId }));
          } catch {
            // Ignore cleanup errors during runtime teardown.
          }
        }
      })
    : null;

function exportSchemaForRust(
  schema: SchemaDefinition<GenericSchema, boolean> | null,
) {
  if (schema === null) {
    return null;
  }
  const tables: Record<string, unknown> = {};
  for (const [name, tableSchema] of Object.entries(schema.tables)) {
    tables[name] = (tableSchema as any).export();
  }
  return {
    schemaValidation: (schema as any).schemaValidation,
    tables,
  };
}

const ROOT_COMPONENT_PATH = "";

class NestedLock {
  private _lock: Promise<void> | null = null;
  private _release: (() => void) | null = null;
  transactionActive = true;

  constructor(
    readonly transactionManager: TransactionManager,
    readonly parent: NestedLock | undefined,
  ) {}

  async acquire() {
    while (this._lock !== null) {
      await this._lock;
    }
    this._lock = new Promise((resolve) => {
      this._release = resolve;
    });
  }

  release() {
    this._lock = null;
    this._release!();
    this._release = null;
  }
}

const nestedTxStorage = new AsyncLocalStorage<NestedLock>();
const authStorage = new AsyncLocalStorage<AuthFake>();
const convexGlobalStorage = new AsyncLocalStorage<ConvexGlobal>();

// Reverses `serializeConvexErrorData` from `convex/server/impl/registration_impl`,
// which `invokeFunction` applies to every ConvexError thrown from a Convex
// function. In production the HTTP client deserializes `.data` via
// `forwardErrorData` before callers see it, so an action catching a
// `ConvexError` from `ctx.runMutation` receives the original object, not a
// JSON string. Apply the same restoration whenever we catch an error from
// `invokeMutation` / `invokeQuery` / `invokeAction`.
function deserializeConvexErrorData(thrown: unknown) {
  if (
    typeof thrown === "object" &&
    thrown !== null &&
    Symbol.for("ConvexError") in thrown &&
    typeof (thrown as { data: unknown }).data === "string"
  ) {
    try {
      (thrown as { data: unknown }).data = jsonToConvex(
        JSON.parse((thrown as { data: string }).data),
      );
    } catch {
      // Data wasn't a serialized JSON string — leave it untouched.
    }
  }
  return thrown;
}

function isSimpleObject(value: unknown) {
  const isObject = typeof value === "object";
  const prototype = Object.getPrototypeOf(value);
  const isSimple =
    prototype === null ||
    prototype === Object.prototype ||
    // Objects generated from other contexts (e.g. across Node.js `vm` modules) will not satisfy the previous
    // conditions but are still simple objects.
    prototype?.constructor?.name === "Object";
  return isObject && isSimple;
}

function valueToValidationJson(value: unknown): unknown {
  if (value === undefined) {
    return { $undefined: null };
  }
  if (
    value === null ||
    typeof value === "boolean" ||
    typeof value === "string"
  ) {
    return value;
  }
  if (typeof value === "number" || typeof value === "bigint") {
    return convexToJson(value);
  }
  if (value instanceof CommitTsPlaceholder) {
    return { $commitTs: null };
  }
  if (value instanceof ArrayBuffer) {
    return convexToJson(value);
  }
  if (Array.isArray(value)) {
    return value.map(valueToValidationJson);
  }
  if (typeof value === "object" && isSimpleObject(value)) {
    const out: Record<string, unknown> = {};
    for (const [k, v] of Object.entries(value)) {
      out[k] = valueToValidationJson(v);
    }
    return out;
  }
  return { $nonSimpleObject: `${value as any}` };
}

type ObjectFieldType = { fieldType: ValidatorJSON; optional: boolean };

type ValidatorJSON =
  | {
      type: "null";
    }
  | { type: "number" }
  | { type: "bigint" }
  | { type: "commitTs" }
  | { type: "boolean" }
  | { type: "string" }
  | { type: "bytes" }
  | { type: "function" }
  | { type: "any" }
  | {
      type: "literal";
      value: JSONValue;
    }
  | { type: "id"; tableName: string }
  | { type: "array"; value: ValidatorJSON }
  | { type: "record"; keys: ValidatorJSON; values: ObjectFieldType }
  | { type: "object"; value: Record<string, ObjectFieldType> }
  | { type: "union"; value: ValidatorJSON[] };

function validateValidatorDefinition(validator: ValidatorJSON) {
  callRust("validateValidatorDefinition", { validator });
}

function syscallImpl() {
  return (op: string, jsonArgs: string) => {
    const args = JSON.parse(jsonArgs);
    const { handleId } = getConvexGlobal();
    const componentPath = getCurrentComponentPath();
    switch (op) {
      case "1.0/getSnapshotTs": {
        return JSON.stringify(callRust("getSnapshotTs", { handleId }));
      }
      case "1.0/queryStream": {
        const { query } = args;
        return JSON.stringify(
          callRust("queryStart", {
            handleId,
            componentPath,
            query,
            trackMetrics: true,
          }),
        );
      }
      case "1.0/queryCleanup": {
        return JSON.stringify(
          callRust("queryCleanup", {
            handleId,
            componentPath,
            queryId: args.queryId ?? null,
          }),
        );
      }
      case "1.0/db/normalizeId": {
        return JSON.stringify(
          callRust("dbNormalizeId", {
            table: args.table,
            idString: args.idString,
          }),
        );
      }
      default: {
        throw new Error(`\`convexTest\` does not support syscall: "${op}"`);
      }
    }
  };
}

class AuthFake {
  constructor(
    private _userIdentity: any = null,
    // The JWT the request was authenticated with, mirroring what the backend
    // derives the identity from. `null` for unauthenticated requests.
    private _token: string | null = null,
  ) {}

  getUserIdentity(): Promise<any> {
    return Promise.resolve(this._userIdentity);
  }

  get token(): string | null {
    return this._token;
  }
}

function base64UrlEncode(value: string) {
  return base64UrlEncodeBytes(new TextEncoder().encode(value));
}

function base64UrlEncodeBytes(bytes: Uint8Array) {
  let binary = "";
  for (const byte of bytes) {
    binary += String.fromCharCode(byte);
  }
  return btoa(binary)
    .replace(/\+/g, "-")
    .replace(/\//g, "_")
    .replace(/=+$/, "");
}

// Limits the backend puts on tokens from `ctx.auth.signJwt`.
const DEPLOYMENT_JWT_MAX_LIFETIME_SECONDS = 60 * 60;
const DEPLOYMENT_JWT_MAX_SIZE = 8000;
const RESERVED_JWT_CLAIM_PREFIXES = ["convex", "cvx"];
// Used as the `iss` origin when the test environment doesn't set
// `CONVEX_CLOUD_URL`, which the backend always does.
const DEFAULT_CONVEX_CLOUD_URL = "https://some-deployment.convex.cloud";

// `ctx.auth` in mutations, which can also sign JWTs with the deployment's key.
// Signing goes through the `1.0/signJwt` syscall, like `convex/server` does.
function mutationAuth(auth: AuthFake) {
  return {
    getUserIdentity: () => auth.getUserIdentity(),
    signJwt: async (options: any) =>
      JSON.parse(
        await getSyscalls().asyncSyscall(
          "1.0/signJwt",
          JSON.stringify(options ?? {}),
        ),
      ),
  };
}

// Mirrors the backend's `1.0/signJwt` syscall, including its validation and
// its order. Tokens are signed with a key generated for the `convexTest`
// instance rather than the deployment's key.
async function signDeploymentJwt(args: any): Promise<string> {
  const { claims: rawClaims = {}, expiresInSeconds } = args ?? {};
  if (
    typeof rawClaims !== "object" ||
    rawClaims === null ||
    Array.isArray(rawClaims)
  ) {
    throw new Error(
      "Invalid arguments for auth.signJwt: claims must be an object",
    );
  }
  if (
    typeof expiresInSeconds !== "number" ||
    !Number.isFinite(expiresInSeconds) ||
    expiresInSeconds < 1
  ) {
    throw new Error(
      "Invalid arguments for auth.signJwt: expiresInSeconds must be a number of seconds, at least 1",
    );
  }
  const claims: Record<string, any> = { ...rawClaims };
  for (const reserved of ["iss", "iat", "exp"]) {
    if (Object.hasOwn(claims, reserved)) {
      throw new Error(
        `The '${reserved}' claim is set by Convex and can't be provided`,
      );
    }
  }
  const reservedPrefixClaim = Object.keys(claims).find((name) =>
    RESERVED_JWT_CLAIM_PREFIXES.some(
      (prefix) =>
        name.slice(0, prefix.length).toLowerCase() === prefix.toLowerCase(),
    ),
  );
  if (reservedPrefixClaim !== undefined) {
    throw new Error(
      `The '${reservedPrefixClaim}' claim can't be provided: claim names ` +
        `starting with 'convex' or 'cvx' are reserved`,
    );
  }
  if (
    Object.hasOwn(claims, "sub") &&
    (typeof claims.sub !== "string" || claims.sub === "")
  ) {
    throw new Error("The 'sub' claim must be a non-empty string");
  }
  // Every token gets a `jti` so verifiers can detect replays. Callers may
  // pick their own.
  if (!Object.hasOwn(claims, "jti")) {
    claims.jti = base64UrlEncodeBytes(
      crypto.getRandomValues(new Uint8Array(16)),
    );
  } else if (typeof claims.jti !== "string" || claims.jti === "") {
    throw new Error("The 'jti' claim must be a non-empty string");
  }
  if (Object.hasOwn(claims, "nbf")) {
    throw new Error(
      "The 'nbf' claim is reserved by Convex and can't be provided",
    );
  }
  validateDeploymentJwtAudience(claims);
  // The backend truncates the lifetime to whole seconds.
  const expiresIn = Math.floor(expiresInSeconds);
  if (expiresIn > DEPLOYMENT_JWT_MAX_LIFETIME_SECONDS) {
    throw new Error(
      `expiresInSeconds must be between 1 second and ${DEPLOYMENT_JWT_MAX_LIFETIME_SECONDS} seconds`,
    );
  }

  const issuedAt = Math.floor(Date.now() / 1000);
  const payload = {
    ...claims,
    iss: deploymentJwtIssuer(getCurrentComponentPath()),
    iat: issuedAt,
    exp: issuedAt + expiresIn,
  };
  const { privateKey, kid } = await getDeploymentJwtKey();
  const header = { alg: "ES256", typ: "JWT", kid };
  const signingInput =
    base64UrlEncode(JSON.stringify(header)) +
    "." +
    base64UrlEncode(JSON.stringify(payload));
  const signature = await crypto.subtle.sign(
    { name: "ECDSA", hash: "SHA-256" },
    privateKey,
    new TextEncoder().encode(signingInput),
  );
  const token = `${signingInput}.${base64UrlEncodeBytes(new Uint8Array(signature))}`;
  if (token.length > DEPLOYMENT_JWT_MAX_SIZE) {
    throw new Error(
      `The token is ${token.length} bytes, over the ${DEPLOYMENT_JWT_MAX_SIZE} byte limit`,
    );
  }
  return token;
}

// Every token is signed with the same key, so `aud` is the only claim a
// verifier can check to reject a token that was meant for another verifier.
function validateDeploymentJwtAudience(claims: Record<string, any>) {
  const isAudience = (aud: unknown) => typeof aud === "string" && aud !== "";
  if (!Object.hasOwn(claims, "aud")) {
    throw new Error(
      "The 'aud' claim is required. Set it to the audience that verifies the token.",
    );
  }
  const aud = claims.aud;
  const valid = Array.isArray(aud)
    ? aud.length > 0 && aud.every(isAudience)
    : isAudience(aud);
  if (!valid) {
    throw new Error(
      "The 'aud' claim must be a non-empty string or a non-empty array of non-empty strings",
    );
  }
}

// The app signs under the deployment's origin and a component under
// `{origin}/components/{path}`.
function deploymentJwtIssuer(componentPath: string) {
  const origin = (
    (typeof process !== "undefined" && process.env.CONVEX_CLOUD_URL) ||
    DEFAULT_CONVEX_CLOUD_URL
  ).replace(/\/+$/, "");
  return componentPath === ROOT_COMPONENT_PATH
    ? origin
    : `${origin}/components/${componentPath}`;
}

function getDeploymentJwtKey() {
  const convex = getConvexGlobal();
  convex.deploymentJwtKey ??= generateDeploymentJwtKey();
  return convex.deploymentJwtKey;
}

async function generateDeploymentJwtKey(): Promise<DeploymentJwtKey> {
  const { privateKey, publicKey } = await crypto.subtle.generateKey(
    { name: "ECDSA", namedCurve: "P-256" },
    false,
    ["sign", "verify"],
  );
  const { x, y } = await crypto.subtle.exportKey("jwk", publicKey);
  // Like the backend, use the key's RFC 7638 thumbprint as its `kid`.
  const thumbprint = await crypto.subtle.digest(
    "SHA-256",
    new TextEncoder().encode(
      JSON.stringify({ crv: "P-256", kty: "EC", x: x!, y: y! }),
    ),
  );
  const kid = base64UrlEncodeBytes(new Uint8Array(thumbprint));
  return {
    privateKey,
    kid,
    publicJwk: {
      kty: "EC",
      crv: "P-256",
      x: x!,
      y: y!,
      kid,
      alg: "ES256",
      use: "sig",
    },
  };
}

// What the backend serves at `${CONVEX_CLOUD_URL}/.well-known/jwks.json`.
async function deploymentJwks(): Promise<DeploymentJwks> {
  const { publicJwk } = await getDeploymentJwtKey();
  return { keys: [{ ...publicJwk }] };
}

// Runs a function that was scheduled, moving its `_scheduled_functions`
// document through the job states around calling it. Scheduled functions run
// without auth context, even if they were scheduled from an authenticated
// function.
async function runScheduledFunction({
  handleId,
  jobId,
  componentPath,
  functionPath,
  args,
  name,
}: {
  handleId: number;
  jobId: GenericId<"_scheduled_functions">;
  componentPath: string;
  functionPath: FunctionPath;
  args: Value;
  name: string;
}) {
  // A scheduled function is its own request: it doesn't inherit the request
  // metadata of whoever scheduled it, and it identifies itself through its
  // job ID.
  const requestMetadata: RequestMetadataFake = {
    ip: null,
    userAgent: null,
    requestId: newRequestId(),
    scheduledFunctionId: jobId,
    authToken: null,
  };
  await requestMetadataStorage.run(requestMetadata, () =>
    authStorage.run(new AuthFake(), async () => {
      const canceled = await withAuth().runInComponent(
        componentPath,
        async () => {
          return callRust<{ canceled: boolean }>("schedulerJobStart", {
            handleId,
            componentPath,
            jobId,
          }).canceled;
        },
      );
      if (canceled) {
        return;
      }
      try {
        await withAuth().fun(functionPath, args);
      } catch (error) {
        console.error(`Error when running scheduled function ${name}`, error);
        await withAuth().runInComponent(componentPath, async () => {
          callRust("schedulerJobComplete", {
            handleId,
            componentPath,
            jobId,
            succeeded: false,
            nowMs: Date.now(),
          });
        });
        return;
      }
      await withAuth().runInComponent(componentPath, async () => {
        callRust("schedulerJobComplete", {
          handleId,
          componentPath,
          jobId,
          succeeded: true,
          nowMs: Date.now(),
        });
      });
    }),
  );
}

function asyncSyscallImpl() {
  return async (op: string, jsonArgs: string): Promise<string> => {
    const args = JSON.parse(jsonArgs);
    const { handleId } = getConvexGlobal();
    const componentPath = getCurrentComponentPath();
    switch (op) {
      case "1.0/get": {
        const { table, id } = args;
        return JSON.stringify(
          callRust("dbGet", {
            handleId,
            componentPath,
            ...(table !== undefined ? { table } : {}),
            id,
            trackMetrics: true,
          }),
        );
      }
      case "1.0/queryStreamNext": {
        return JSON.stringify(
          callRust("queryNext", {
            handleId,
            componentPath,
            queryId: args.queryId,
            trackMetrics: true,
          }),
        );
      }
      case "1.0/queryPage": {
        const {
          query,
          cursor,
          endCursor,
          pageSize,
          maximumRowsRead,
          maximumBytesRead,
        } = args;
        const pagination = executionContextStorage.getStore()?.pagination;
        if (pagination) {
          pagination.calls += 1;
          if (pagination.calls > 1) {
            throw new Error(
              "Only a single paginated query (`.paginate()`) is allowed per " +
                "query, including nested query calls and component calls. " +
                "This is a Convex limit: https://docs.convex.dev/database/pagination",
            );
          }
        }
        return JSON.stringify(
          callRust("queryPaginate", {
            handleId,
            componentPath,
            query,
            cursor,
            endCursor: endCursor ?? null,
            pageSize,
            maximumRowsRead: maximumRowsRead ?? null,
            maximumBytesRead: maximumBytesRead ?? null,
            trackMetrics: true,
          }),
        );
      }
      case "1.0/insert": {
        return JSON.stringify(
          callRust("dbInsert", {
            handleId,
            componentPath,
            table: args.table,
            value: args.value,
            nowMs: Date.now(),
            trackMetrics: true,
          }),
        );
      }
      case "1.0/shallowMerge": {
        const { table, id, value } = args;
        callRust("dbPatch", {
          handleId,
          componentPath,
          ...(table !== undefined ? { table } : {}),
          id,
          value,
          trackMetrics: true,
        });
        return JSON.stringify({});
      }
      case "1.0/replace": {
        const { table, id, value } = args;
        callRust("dbReplace", {
          handleId,
          componentPath,
          ...(table !== undefined ? { table } : {}),
          id,
          value,
          trackMetrics: true,
        });
        return JSON.stringify({});
      }
      case "1.0/remove": {
        const { table, id } = args;
        callRust("dbDelete", {
          handleId,
          componentPath,
          ...(table !== undefined ? { table } : {}),
          id,
          trackMetrics: true,
        });
        return JSON.stringify({});
      }
      case "1.0/getTransactionMetrics": {
        return JSON.stringify(callRust("getTransactionMetrics", { handleId }));
      }
      case "1.0/getFunctionMetadata": {
        const ctx = executionContextStorage.getStore();
        if (!ctx) {
          throw new Error(
            "getFunctionMetadata() can only be called from within a Convex function.",
          );
        }
        return JSON.stringify(
          convexToJson({
            name: ctx.udfPath,
            componentPath: ctx.componentPath,
          }),
        );
      }
      case "1.0/getRequestMetadata": {
        const ctx = executionContextStorage.getStore();
        const requestMetadata = requestMetadataStorage.getStore();
        if (ctx === undefined || requestMetadata === undefined) {
          throw new Error(
            "getRequestMetadata() can only be called from a mutation, action " +
              "or HTTP action. It is not available in queries or outside of a " +
              "Convex function.",
          );
        }
        if (ctx.udfType === "query") {
          throw new Error(
            "getRequestMetadata() can only be called from a mutation, action " +
              "or HTTP action. It is not available in queries.",
          );
        }
        return JSON.stringify(convexToJson(requestMetadata));
      }
      case "1.0/getDeploymentMetadata": {
        return JSON.stringify(
          convexToJson({
            name: "test",
            region: null,
            class: "s16",
          }),
        );
      }
      case "1.0/actions/query": {
        const { name, args: queryArgs } = args;
        return JSON.stringify(
          convexToJson(
            await withAuth().runQuery(makeFunctionReference(name), queryArgs),
          ),
        );
      }
      case "1.0/actions/mutation": {
        const { name, args: mutationArgs } = args;
        return JSON.stringify(
          convexToJson(
            await withAuth().runMutation(
              makeFunctionReference(name),
              mutationArgs,
            ),
          ),
        );
      }
      case "1.0/actions/action": {
        const { name, args: actionArgs } = args;
        return JSON.stringify(
          convexToJson(
            await withAuth().runAction(makeFunctionReference(name), actionArgs),
          ),
        );
      }
      case "1.0/runUdf": {
        const {
          udfType,
          name,
          reference,
          functionHandle,
          args: udfArgsJson,
          transactionLimits,
        } = args;
        const udfArgs = jsonToConvex(udfArgsJson);
        const functionPath = getFunctionPathFromAddress({
          name,
          reference,
          functionHandle,
        });
        if (udfType === "query") {
          return JSON.stringify(
            convexToJson(
              await withAuth().queryFromPath(
                functionPath,
                udfArgs,
                transactionLimits,
              ),
            ),
          );
        }
        if (udfType === "snapshotQuery") {
          return JSON.stringify(
            convexToJson(
              await withAuth().snapshotQueryFromPath(
                functionPath,
                udfArgs,
                transactionLimits,
              ),
            ),
          );
        }
        if (udfType === "mutation") {
          return JSON.stringify(
            convexToJson(
              await withAuth().mutationFromPath(
                functionPath,
                udfArgs,
                transactionLimits,
              ),
            ),
          );
        }
        throw new Error(
          `\`convexTest\` does not support udf type: "${udfType}"`,
        );
      }
      case "1.0/createFunctionHandle": {
        const { name, reference, functionHandle } = args;
        const functionPath = getFunctionPathFromAddress({
          name,
          reference,
          functionHandle,
        });
        // Load the component eagerly so a missing registration fails here.
        getComponentInfo(functionPath.componentPath);
        const handle = createFunctionHandle(functionPath);
        return JSON.stringify(handle);
      }

      case "1.0/actions/schedule": {
        return await withAuth().run(async () => {
          return await getSyscalls().asyncSyscall("1.0/schedule", jsonArgs);
        });
      }
      case "1.0/schedule": {
        const {
          name,
          reference,
          functionHandle,
          args: fnArgs,
          ts: tsInSecs,
        } = args;
        const functionAddress = { name, reference, functionHandle };
        const functionPath = getFunctionPathFromAddress(functionAddress);
        // Load the component eagerly so a missing registration fails here.
        getComponentInfo(functionPath.componentPath);

        const parsedArgs = jsonToConvex(fnArgs);
        const { jobId } = callRust<{
          jobId: GenericId<"_scheduled_functions">;
        }>("scheduleJob", {
          handleId,
          componentPath,
          udfPath: functionPath.udfPath,
          args: fnArgs,
          tsInSecs,
          nowMs: Date.now(),
          trackMetrics: true,
        });
        // Capture the current test's ConvexGlobal so the scheduled
        // function callback (which runs via setTimeout, outside the
        // original ALS context) uses the correct test state.
        const capturedGlobal = getConvexGlobal();
        const scheduler = capturedGlobal.scheduler;
        // Queue the setTimeout outside any nested-mutation ALS context so
        // the scheduled function starts as a fresh top-level execution
        // rather than inheriting a stale parent lock.
        nestedTxStorage.exit(() => {
          frameworkSetLongTimeout(
            () => {
              scheduler.timerFired();
              const promise = convexGlobalStorage
                .run(capturedGlobal, () =>
                  runScheduledFunction({
                    handleId,
                    jobId,
                    componentPath,
                    functionPath,
                    args: parsedArgs,
                    name,
                  }),
                )
                .finally(() => {
                  scheduler.finish(promise);
                });
              scheduler.add(promise);
            },
            // Like the backend's scheduler, measure the due time against the
            // wall clock, not the scheduling transaction's pinned time.
            Math.max(0, tsInSecs * 1000 - frameworkNow()),
          );
        });
        return JSON.stringify(convexToJson(jobId));
      }
      case "1.0/actions/cancel_job": {
        await withAuth().run(async () => {
          callRust("schedulerCancelJob", {
            handleId,
            componentPath,
            jobId: args.id,
          });
        });
        return JSON.stringify({});
      }
      case "1.0/actions/vectorSearch": {
        const {
          query: { indexName, limit, vector, expressions },
        } = args;
        return JSON.stringify(
          callRust("vectorSearch", {
            handleId,
            componentPath,
            indexName,
            vector,
            // Probably an unintentional implementation in Convex
            // where expressions is only a single expression
            expressions: expressions === null ? [] : [expressions],
            limit,
          }),
        );
      }
      case "1.0/cancel_job": {
        const { id } = args;
        if (requestMetadataStorage.getStore()?.scheduledFunctionId === id) {
          // The backend gates this on the function's installed Convex version.
          const [major, minor] = version.split(".").map(Number);
          if (major > 1 || (major === 1 && minor >= 50)) {
            throw new Error(
              "ScheduledFunctionCancelingItself: A mutation cannot cancel itself",
            );
          }
          console.warn(
            "A scheduled mutation canceling itself is deprecated and will throw an error in a future version of Convex.",
          );
          return JSON.stringify(null);
        }
        callRust("schedulerCancelJob", {
          handleId,
          componentPath,
          jobId: id,
        });
        return JSON.stringify({});
      }
      case "1.0/storageDelete": {
        const { storageId } = args;
        await writeToDatabase(async () => {
          callRust("storageDelete", {
            handleId,
            componentPath,
            storageId,
            trackMetrics: true,
          });
        });
        return JSON.stringify({});
      }
      case "1.0/storageGetUrl": {
        const { storageId } = args;
        return JSON.stringify(
          callRust("storageGetUrl", {
            handleId,
            componentPath,
            storageId,
          }),
        );
      }
      case "1.0/storageStore": {
        const { blob, contentType, sha256: expectedSha256 } = args;
        const storageId = await writeToDatabase(async () => {
          return callRust<{ storageId: string }>("storageStore", {
            handleId,
            componentPath,
            blobBase64: blob,
            contentType: contentType || null,
            expectedSha256: expectedSha256 ?? null,
            nowMs: Date.now(),
            trackMetrics: true,
          }).storageId;
        });
        return JSON.stringify(convexToJson(storageId));
      }
      case "1.0/storageGet": {
        const { storageId } = args;
        return JSON.stringify(
          callRust("storageGet", {
            handleId,
            componentPath,
            storageId,
            trackMetrics: true,
          }),
        );
      }
      case "1.0/storageGenerateUploadUrl": {
        return JSON.stringify(
          callRust("storageGenerateUploadUrl", { handleId }),
        );
      }
      case "1.0/count": {
        const { table } = args;
        return JSON.stringify(
          callRust("dbCount", { handleId, componentPath, table }),
        );
      }
      case "1.0/auditLog": {
        return JSON.stringify(null);
      }
      case "1.0/createServiceToken":
      case "1.0/getServiceUrl": {
        const udfType = executionContextStorage.getStore()?.udfType;
        if (udfType !== "action" && udfType !== "http") {
          throw new Error(`Unknown async operation ${op}`);
        }
        const { service } = args;
        if (service !== "ai-gateway") {
          throw new Error(`Unsupported Convex service: ${String(service)}`);
        }
        if (op === "1.0/getServiceUrl") {
          return JSON.stringify("https://ai-gateway.convex.test");
        }
        // An unsecured, short-lived test credential cannot authenticate to a
        // real service. The reserved .test URL above avoids production endpoints.
        const iat = Math.floor(Date.now() / 1000);
        const header = base64UrlEncode(
          JSON.stringify({ alg: "none", typ: "JWT" }),
        );
        const payload = base64UrlEncode(
          JSON.stringify({
            iss: "convex-test",
            aud: service,
            iat,
            exp: iat + 300,
          }),
        );
        return JSON.stringify(`${header}.${payload}.`);
      }
      case "1.0/signJwt": {
        // Signing reads the current time, which query caching could serve
        // stale, so the backend only allows it in mutations. Actions don't
        // route this syscall at all.
        const udfType = executionContextStorage.getStore()?.udfType;
        if (udfType === "query") {
          throw new Error(
            "ctx.auth.signJwt() can't be called from a query. Call it from a mutation.",
          );
        }
        if (udfType !== "mutation") {
          throw new Error(`Unknown async operation ${op}`);
        }
        return JSON.stringify(await signDeploymentJwt(args));
      }
      case "1.0/getDeploymentJwks": {
        // Allowed everywhere: the keys are deployment state, not a fresh
        // value like a token's `iat` and `exp`.
        return JSON.stringify(await deploymentJwks());
      }
      default: {
        throw new Error(
          `\`convexTest\` does not support async syscall: "${op}"`,
        );
      }
    }
  };
}

function jsSyscallImpl() {
  return async (op: string, args: Record<string, any>): Promise<any> => {
    const { handleId } = getConvexGlobal();
    const componentPath = getCurrentComponentPath();
    switch (op) {
      case "storage/storeBlob": {
        const { blob } = args as { blob: Blob };
        return await writeToDatabase(async () => {
          const bytes = new Uint8Array(await blob.arrayBuffer());
          const blobBase64 = Base64.fromByteArray(bytes);
          return callRust<{ storageId: string }>("storageStore", {
            handleId,
            componentPath,
            blobBase64,
            contentType: blob.type || null,
            expectedSha256: null,
            nowMs: Date.now(),
            trackMetrics: false,
          }).storageId;
        });
      }
      case "storage/getBlob": {
        const { storageId } = args as { storageId: GenericId<"_storage"> };
        const res = callRust<{
          blob: string;
          contentType: string | null;
        } | null>("storageGet", {
          handleId,
          componentPath,
          storageId,
          trackMetrics: false,
        });
        if (res === null) {
          return null;
        }
        const bytes = Base64.toByteArray(res.blob) as Uint8Array<ArrayBuffer>;
        return new Blob([bytes], { type: res.contentType ?? undefined });
      }
      default: {
        throw new Error(`\`convexTest\` does not support js syscall: "${op}"`);
      }
    }
  };
}

// If we're in action, wrap the write in a transaction.
async function writeToDatabase<T>(impl: () => Promise<T>) {
  if (!getTransactionManager().isInCurrentTransaction()) {
    return await withAuth().run(async () => {
      return await impl();
    });
  } else {
    return await impl();
  }
}

export type TestConvex<SchemaDef extends SchemaDefinition<any, boolean>> =
  TestConvexRoot<DataModelFromSchemaDefinition<SchemaDef>>;

/**
 * A component registration function that can return its generated `ComponentApi`.
 *
 * Returning typed component references lets `defineTestApp` infer the component
 * API. If the component doesn't export a `register` function from their /test
 * entrypoint that returns the ComponentApi, it can be cast like
 * `{ register: componentTest.register as ComponentRegistration<ComponentApi> }`.
 *
 * Note: `defineTestApp` does not use the returned value.
 */
export type ComponentRegistration<Api> = (
  t: TestConvexRoot<any>,
  name: string,
) => Api | void;

// Match generated ComponentApi<Name> references for each named installation.
type ComponentApiForName<Api, Name extends string> =
  Api extends FunctionReference<
    infer Type,
    infer Visibility,
    infer Args,
    infer ReturnType
  >
    ? FunctionReference<Type, Visibility, Args, ReturnType, Name>
    : { [Key in keyof Api]: ComponentApiForName<Api[Key], Name> };

type ComponentRegistrations = Record<
  string,
  { register: ComponentRegistration<any> }
>;

type RegisteredComponents<Components extends ComponentRegistrations> = {
  [
    Name in keyof Components
  ]: Components[Name]["register"] extends ComponentRegistration<infer Api>
    ? ComponentApiForName<Api, Name & string>
    : never;
};

/** Schema-bound function builders for an in-memory test application. */
export type TestApp<
  SchemaDef extends SchemaDefinition<any, boolean>,
  Components extends ComponentRegistrations = Record<never, never>,
> = {
  /** Typed references to the configured component instances. */
  components: RegisteredComponents<Components>;
  query: QueryBuilder<DataModelFromSchemaDefinition<SchemaDef>, "public">;
  internalQuery: QueryBuilder<
    DataModelFromSchemaDefinition<SchemaDef>,
    "internal"
  >;
  mutation: MutationBuilder<DataModelFromSchemaDefinition<SchemaDef>, "public">;
  internalMutation: MutationBuilder<
    DataModelFromSchemaDefinition<SchemaDef>,
    "internal"
  >;
  action: ActionBuilder<DataModelFromSchemaDefinition<SchemaDef>, "public">;
  internalAction: ActionBuilder<
    DataModelFromSchemaDefinition<SchemaDef>,
    "internal"
  >;
  /**
   * Define function modules by their paths, e.g. `test` or `test/callbacks`,
   * without a leading `./` or file extension. Values are module exports,
   * rather than the import functions returned by `import.meta.glob`.
   *
   * References have the same types and behavior as generated Convex APIs.
   * Public functions appear in `api` and internal functions in `internal`.
   * Handlers referencing this API may need explicit return type annotations
   * to break TypeScript inference cycles.
   */
  defineModules<Modules extends Record<string, object>>(
    this: void,
    modules: Modules,
  ): TestAppDefinition<SchemaDef, Modules>;
};

/** Typed function references and a factory for fresh test instances. */
export type TestAppDefinition<
  SchemaDef extends SchemaDefinition<any, boolean>,
  Modules extends Record<string, object>,
> = {
  api: FilterApi<ApiFromModules<Modules>, FunctionReference<any, "public">>;
  internal: FilterApi<
    ApiFromModules<Modules>,
    FunctionReference<any, "internal">
  >;
  /**
   * Create fresh test state and register the configured components. Additional
   * components can be registered using their helpers or `t.registerComponent`.
   * `transactionLimits` has the same meaning as in `convexTest`.
   */
  createTest(
    this: void,
    options?: { transactionLimits?: Partial<TransactionMetrics> | boolean },
  ): TestConvex<SchemaDef>;
};

/**
 * Define an in-memory test application without generated files.
 *
 * The returned function builders are typed against `schema`. Pass modules of
 * registered functions to `defineModules` to get typed `api` and `internal`
 * references and a `createTest` factory. Each call to `createTest` creates fresh
 * test state and returns a normal {@link TestConvex}, which can be passed to
 * component testing helpers such as `componentTest.register(t)`.
 *
 * Optional `components` map keys are instance names. Each helper's `register`
 * function runs on every `createTest()` call. Helpers returning `ComponentApi`
 * provide typed references in `app.components`. Helpers returning `void` can be
 * cast to {@link ComponentRegistration} to supply their API type.
 *
 * @example
 * const app = defineTestApp({
 *   schema,
 *   components: { sampleComponent: sampleComponentTest },
 * });
 * const { api, createTest } = app.defineModules({
 *   test: {
 *     bar: app.mutation({
 *       args: { text: v.string() },
 *       returns: v.id("messages"),
 *       handler: async (ctx, args) => ctx.db.insert("messages", args),
 *     }),
 *   },
 * });
 * const t = createTest();
 * await t.mutation(api.test.bar, { text: "hello" });
 * await t.query(app.components.sampleComponent.public.count, { name: "beans" });
 */
export function defineTestApp<
  SchemaDef extends SchemaDefinition<any, boolean>,
  Components extends ComponentRegistrations = Record<never, never>,
>({
  schema,
  components,
}: {
  schema: SchemaDef;
  components?: Components;
}): TestApp<SchemaDef, Components> {
  const registrations = Object.entries(components ?? {});
  for (const [name] of registrations) {
    if (name.length === 0 || name.includes("/") || name.includes(" ")) {
      throw new Error(
        `Invalid component instance name "${name}": expected a nonempty name without slashes or spaces. Register nested components inside the parent's "register" function.`,
      );
    }
  }
  return {
    components: componentsGeneric() as RegisteredComponents<Components>,
    query: queryGeneric,
    internalQuery: internalQueryGeneric,
    mutation: mutationGeneric,
    internalMutation: internalMutationGeneric,
    action: actionGeneric,
    internalAction: internalActionGeneric,

    defineModules<Modules extends Record<string, object>>(modules: Modules) {
      const moduleMap = new Map(Object.entries(modules));
      const loadModule = async (path: string) => {
        const module = moduleMap.get(path);
        if (module === undefined) {
          throw new Error(`Could not find module for: "${path}"`);
        }
        return module;
      };
      const fullApi = anyApi as unknown as ApiFromModules<Modules>;
      return {
        api: filterApi<typeof fullApi, FunctionReference<any, "public">>(
          fullApi,
        ),
        internal: filterApi<typeof fullApi, FunctionReference<any, "internal">>(
          fullApi,
        ),
        createTest(
          options: {
            transactionLimits?: Partial<TransactionMetrics> | boolean;
          } = {},
        ): TestConvex<SchemaDef> {
          const t = createConvexTest(
            schema,
            loadModule,
            options.transactionLimits ?? false,
          );
          for (const [name, registration] of registrations) {
            const result = registration.register(t, name);
            if (typeof result?.then === "function") {
              throw new Error(
                `Component registration for "${name}" returned a Promise. ` +
                  `The "register" function must be synchronous.`,
              );
            }
          }
          return t;
        },
      };
    },
  };
}

export type TestConvexForDataModel<DataModel extends GenericDataModel> = {
  /**
   * Call a public or internal query, or run an inline query function.
   *
   * @param query A {@link FunctionReference} for the query, or an inline
   *   async function that receives a query context.
   * @param args  An arguments object for the query. If this is omitted,
   *   the arguments will be `{}`. Not used for inline functions.
   * @returns A `Promise` of the query's result.
   */
  query: <
    QueryOrFunc extends
      | FunctionReference<"query", any>
      | FunctionReference_future<"query", any>
      | ((ctx: GenericQueryCtx<DataModel>) => Promise<any>),
  >(
    queryOrFunc: QueryOrFunc,
    ...args: QueryOrFunc extends
      FunctionReference<"query", any> | FunctionReference_future<"query", any>
      ? OptionalRestArgs<QueryOrFunc>
      : []
  ) => Promise<
    QueryOrFunc extends
      FunctionReference<"query", any> | FunctionReference_future<"query", any>
      ? FunctionReturnType<QueryOrFunc>
      : QueryOrFunc extends (ctx: any) => Promise<infer Output>
        ? Output
        : never
  >;

  /**
   * Call a public or internal mutation, or run an inline mutation function.
   *
   * @param mutation A {@link FunctionReference} for the mutation, or an inline
   *   async function that receives a mutation context.
   * @param args  An arguments object for the mutation. If this is omitted,
   *   the arguments will be `{}`. Not used for inline functions.
   * @returns A `Promise` of the mutation's result.
   */
  mutation: <
    MutationOrFunc extends
      | FunctionReference<"mutation", any>
      | FunctionReference_future<"mutation", any>
      | ((ctx: GenericMutationCtx<DataModel>) => Promise<any>),
  >(
    mutationOrFunc: MutationOrFunc,
    ...args: MutationOrFunc extends
      | FunctionReference<"mutation", any>
      | FunctionReference_future<"mutation", any>
      ? OptionalRestArgs<MutationOrFunc>
      : []
  ) => Promise<
    MutationOrFunc extends
      | FunctionReference<"mutation", any>
      | FunctionReference_future<"mutation", any>
      ? FunctionReturnType<MutationOrFunc>
      : MutationOrFunc extends (ctx: any) => Promise<infer Output>
        ? Output
        : never
  >;

  /**
   * Call a public or internal action, or run an inline action function.
   *
   * @param action A {@link FunctionReference} for the action, or an inline
   *   async function that receives an action context.
   * @param args  An arguments object for the action. If this is omitted,
   *   the arguments will be `{}`. Not used for inline functions.
   * @returns A `Promise` of the action's result.
   */
  action: <
    ActionOrFunc extends
      | FunctionReference<"action", any>
      | FunctionReference_future<"action", any>
      | ((ctx: GenericActionCtx<DataModel>) => Promise<any>),
  >(
    actionOrFunc: ActionOrFunc,
    ...args: ActionOrFunc extends
      FunctionReference<"action", any> | FunctionReference_future<"action", any>
      ? OptionalRestArgs<ActionOrFunc>
      : []
  ) => Promise<
    ActionOrFunc extends
      FunctionReference<"action", any> | FunctionReference_future<"action", any>
      ? FunctionReturnType<ActionOrFunc>
      : ActionOrFunc extends (ctx: any) => Promise<infer Output>
        ? Output
        : never
  >;

  /**
   * Read from and write to the mock backend.
   *
   * The callback runs in a transaction, so `fetch` and timers are unavailable.
   * Perform setup that needs them in the test body before calling `run`.
   *
   * @param func The async function that reads or writes to the mock backend.
   *   It receives a ctx as its first argument that conforms to
   *   {@link GenericMutationCtx},
   *   so it can be passed to functions that expect either context, use file
   *   storage, etc.
   * @returns A `Promise` of the function's result.
   */
  run: <Output>(
    func: (
      ctx: GenericMutationCtx<DataModel> &
        Pick<
          GenericActionCtx<DataModel>,
          "storage"
          // ActionCtx support was added in 0.0.40, removed in 0.0.41, should be added back in the future.
          // | "runAction"
          // | "vectorSearch"
        >,
    ) => Promise<Output>,
  ) => Promise<Output>;

  /**
   * Call an HTTP action.
   *
   * @param path The request URL's path and optional query and fragment.
   * @param init Standard `fetch` options.
   */
  fetch(pathQueryFragment: string, init?: RequestInit): Promise<Response>;

  /**
   * Wait for all scheduled functions currently in the "inProgress" state
   * to either finish successfully or fail.
   *
   * Use in combination with `vi.useFakeTimers()` and `vi.runAllTimers()`
   * to control precisely the execution of scheduled functions.
   *
   * Typically:
   * 1. Use `vi.runAllTimers()` or similar to advance
   *   time such that a function is scheduled.
   * 2. Use `finishInProgressScheduledFunctions()` to wait for the function
   *    to finish.
   */
  finishInProgressScheduledFunctions: () => Promise<void>;

  /**
   * Wait for all currently scheduled functions and any functions they
   * schedule to either finish successfully or fail.
   *
   * Use in combination with `vi.useFakeTimers()` to test scheduled functions.
   *
   * Fake timers only need to be active for this call: functions scheduled
   * while real timers were active are drained too, as long as their
   * scheduled time has already passed on the real clock (e.g. scheduled
   * with `runAfter(0)`). Ones whose real-clock time hasn't arrived are
   * skipped, since they cannot be forced to fire by advancing fake timers.
   *
   * @param advanceTimers Function that advances timers,
   *   usually `vi.runAllTimers`. This function will be called in a loop
   *   with `finishInProgressScheduledFunctions()`.
   * @param maxIterations Optional maximum number of iterations to run
   *   scheduled functions. If not provided, defaults to 100. This prevents
   *   infinite loops if scheduled functions keep scheduling more functions.
   */
  finishAllScheduledFunctions: (
    advanceTimers: () => void,
    maxIterations?: number,
  ) => Promise<void>;

  /**
   * To test functions which depend on the current authenticated user identity
   * you can create a version of the `t` accessor with given user identity
   * attributes.
   *
   * The instance this is called on is not affected, and it is possible to call
   * `withIdentity` on the returned value again to call functions with a new identity.
   *
   * @param identity A subset of {@link UserIdentity} attributes. If you
   *   don't provide `issuer`, `subject` or `tokenIdentifier` they are
   *   generated automatically.
   */
  withIdentity(
    identity: Partial<UserIdentity>,
  ): TestConvexForDataModel<DataModel>;
  /**
   * To test functions which depend on the metadata of the request that
   * triggered them, available via `ctx.meta.getRequestMetadata()`, you can
   * create a version of the `t` accessor with a given IP address and user
   * agent.
   *
   * Attributes that aren't provided are `null`, and calling this method again
   * replaces both of them.
   *
   * @param metadata The `ip` and `userAgent` of the request.
   */
  withRequestMetadata(
    metadata: Partial<Pick<RequestMetadata, "ip" | "userAgent">>,
  ): TestConvexForDataModel<DataModel>;

  /**
   * The public keys that verify tokens signed by `ctx.auth.signJwt`, like the
   * JWKS the backend serves at `${CONVEX_CLOUD_URL}/.well-known/jwks.json`.
   *
   * Each `convexTest` instance signs with its own key, so the JWKS only
   * verifies tokens signed by the same instance.
   *
   * ```ts
   * import { createLocalJWKSet, jwtVerify } from "jose";
   *
   * const { payload } = await jwtVerify(token, createLocalJWKSet(await t.jwks()));
   * ```
   */
  jwks(): Promise<DeploymentJwks>;
};

/**
 * A JSON Web Key Set, as returned by {@link TestConvexForDataModel.jwks}.
 */
export type DeploymentJwks = { keys: DeploymentJwk[] };

/**
 * A public key that verifies tokens signed by `ctx.auth.signJwt`.
 */
export type DeploymentJwk = {
  kty: "EC";
  crv: "P-256";
  x: string;
  y: string;
  kid: string;
  alg: "ES256";
  use: "sig";
};

/**
 * The accessor returned by {@link convexTest}. In addition to running
 * functions, it can register components.
 */
export type TestConvexRoot<DataModel extends GenericDataModel> = {
  /**
   * Register a component, so that the functions of the app under test can call
   * it.
   *
   * @returns References to the component's functions, typed as `ComponentApi`.
   */
  registerComponent: <ComponentApi = unknown>(
    componentPath: string,
    schema: SchemaDefinition<GenericSchema, boolean>,
    glob: Record<string, () => Promise<any>>,
  ) => ComponentApi;
} & TestConvexForDataModel<DataModel>;

/**
 * @deprecated Use {@link TestConvexRoot} instead.
 */
export type TestConvexForDataModelAndIdentity<
  DataModel extends GenericDataModel,
> = TestConvexRoot<DataModel>;

function getComponentInfo(componentPath: string): ComponentInfo {
  const convex = getConvexGlobal();
  if (convex.components[componentPath] === undefined) {
    throw new Error(formatUnregisteredComponentError(componentPath));
  }
  return convex.components[componentPath];
}

function formatUnregisteredComponentError(componentPath: string): string {
  const convex = getConvexGlobal();
  const registered = Object.keys(convex.components).filter(
    (p) => p !== ROOT_COMPONENT_PATH,
  );
  const registeredHint =
    registered.length === 0
      ? "No components have been registered on this `convexTest` instance."
      : `Registered components: ${registered.map((p) => `"${p}"`).join(", ")}.`;
  return (
    `Component "${componentPath}" is not registered on this \`convexTest\` instance. ` +
    `If it is a published component, import its test helper and call it on \`t\` ` +
    `(e.g. \`import { register } from "<component>/test"; register(t);\`). ` +
    `Otherwise call \`t.registerComponent("${componentPath}", componentSchema, componentModules)\` directly ` +
    `(see https://docs.convex.dev/components/using#testing-components). ` +
    registeredHint
  );
}

function getTransactionManager() {
  return getConvexGlobal().transactionManager;
}

function getCurrentComponentPath() {
  return (
    executionContextStorage.getStore()?.componentPath ?? ROOT_COMPONENT_PATH
  );
}

function getModules() {
  return getModulesForComponent(getCurrentComponentPath());
}

function getModulesForComponent(componentPath: string) {
  return getComponentInfo(componentPath).modules;
}

function getSyscalls() {
  return getConvexGlobal() as {
    syscall: ReturnType<typeof syscallImpl>;
    asyncSyscall: ReturnType<typeof asyncSyscallImpl>;
  };
}

function moduleCache(specifiedModules?: Record<string, () => Promise<any>>) {
  const modules = specifiedModules ?? import.meta.glob("./convex/**/*.*s");
  const prefix = findModulesRoot(
    Object.keys(modules),
    specifiedModules !== undefined,
  );
  const modulesWithoutExtension = Object.fromEntries(
    Object.entries(modules).map(([path, module]) => [
      path.replace(/\.[^.]+$/, ""),
      module,
    ]),
  );
  return async (path: string) => {
    const module = modulesWithoutExtension[prefix + path];
    if (module === undefined) {
      throw new Error(`Could not find module for: "${path}"`);
    }
    return await module();
  };
}

function findModulesRoot(modulesPaths: string[], userProvidedModules: boolean) {
  // Local components can have their own `_generated` directories, so pick the
  // shallowest one, which belongs to the app itself.
  const depth = (path: string) =>
    path.split("_generated", 1)[0].split("/").length;
  const [generatedFilePath] = modulesPaths
    .filter((path) => path.includes("_generated"))
    .sort((a, b) => depth(a) - depth(b));
  if (generatedFilePath !== undefined) {
    return generatedFilePath.split("_generated", 2)[0];
  }

  throw new Error(
    'Could not find the "_generated" directory, make sure to run ' +
      "`npx convex dev` or `npx convex codegen`. " +
      (userProvidedModules
        ? "Make sure your `import.meta.glob` includes the files in the " +
          '"_generated" directory'
        : "If your Convex functions aren't defined in a directory " +
          'called "convex" sibling to your node_modules, ' +
          "provide the second argument to `convexTest`"),
  );
}

type ComponentInfo = {
  modules: ReturnType<typeof moduleCache>;
};

type FunctionPath = {
  // e.g. "aggregate"
  componentPath: string;
  // e.g. "messages:list"
  udfPath: string;
};

type UdfType = "query" | "mutation" | "action" | "http";

type ExecutionContext = {
  componentPath: string;
  udfPath: string;
  udfType: UdfType;
  depth: number; // 0 = top-level, 1+ = nested
  // Queries share this counter with their nested queries, including components.
  // Mutations have no counter; each query they call gets a fresh one.
  pagination?: { calls: number };
};

const executionContextStorage = new AsyncLocalStorage<ExecutionContext>();

type RequestMetadataFake = {
  ip: string | null;
  userAgent: string | null;
  requestId: string;
  scheduledFunctionId: string | null;
  authToken: string | null;
};

// The request metadata of the innermost top-level function execution. Nested
// calls (including calls into components) inherit it, so it is only created
// when a function is called from the test itself, and replaced when a
// scheduled function starts.
const requestMetadataStorage = new AsyncLocalStorage<RequestMetadataFake>();

// The request attributes a test accessor was configured with, which only
// apply to the functions the accessor itself calls.
type RequestOptions = { ip: string | null; userAgent: string | null };

const DEFAULT_REQUEST_OPTIONS: RequestOptions = { ip: null, userAgent: null };

// Request IDs are internal bookkeeping. Generating them must not consume a
// handler's mocked randomness, so they come from a counter instead of `crypto`
// or `Math.random`. The prefix marks these as test-only IDs.
let nextRequestId = 0;

function newRequestId() {
  return `fake-request-id-${nextRequestId++}`;
}

type ConvexGlobal = {
  handleId: number;
  components: Record<string, ComponentInfo>;
  transactionManager: TransactionManager;
  scheduler: Scheduler;
  syscall: (op: string, args: any) => any;
  asyncSyscall: (op: string, args: any) => Promise<any>;
  jsSyscall: (op: string, args: any) => Promise<any>;
  // Generated on the first `ctx.auth.signJwt` call.
  deploymentJwtKey: Promise<DeploymentJwtKey> | null;
};

type DeploymentJwtKey = {
  privateKey: CryptoKey;
  kid: string;
  publicJwk: DeploymentJwk;
};

function getConvexGlobal(): ConvexGlobal {
  const store = convexGlobalStorage.getStore();
  if (!store) {
    throw new Error(
      "No active convexTest context. " +
        "Make sure you are calling methods on the object returned by convexTest().",
    );
  }
  return store;
}

/*
 * Globals that libraries (e.g. workflow engines) may override during a handler.
 * Each invocation gets its own AsyncLocalStorage context. Nested Convex calls
 * start from the test environment's globals, with their own runtime restrictions,
 * instead of inheriting the caller's overrides.
 *
 * Known limitation: isolation relies on the getters/setters installed below:
 * ✅ `globalThis.Math = replacement` calls the setter, isolating the replacement.
 * ❌ `delete globalThis.crypto` removes the getter/setter entirely.
 * ❌ `Object.defineProperty(globalThis, "Math", { value: replacement })` replaces
 *    the getter/setter without calling it, changing the global for all handlers.
 * ❌ `Math.random = replacement` changes a property of the shared Math object,
 *    without calling the setter for globalThis.Math.
 *
 * At handler entry we rewrap globals replaced by test setup (including
 * vi.stubGlobal), using the replacement as the shared default. Replacing or
 * deleting a property while a handler is running bypasses isolation, including
 * when another test changes its shared mocks.
 *
 * To work around this limitation, assign a replacement object to the global.
 * To make a global's value unavailable, assign undefined instead of using delete
 * (the property remains present). Only the globals listed below that are present
 * and configurable in the test environment can be isolated. Assignments outside
 * handlers change the shared test environment and must be restored by the test.
 */
const PATCHABLE_GLOBALS = [
  "setTimeout",
  "clearTimeout",
  "setInterval",
  "clearInterval",
  "fetch",
  "Date",
  "Math",
  "console",
  "process",
  "crypto",
  "Crypto",
  "CryptoKey",
  "SubtleCrypto",
  "atob",
  "btoa",
  "Request",
  "Response",
  "Headers",
  "URL",
  "URLSearchParams",
  "AbortController",
  "TextEncoder",
  "TextDecoder",
  "structuredClone",
  "queueMicrotask",
  "performance",
] as const;

type GlobalOverrides = Record<string, unknown>;
const globalOverridesStorage = new AsyncLocalStorage<GlobalOverrides>();

// Framework clocks honor test setup (including fake timers), but not a
// handler's pinned Date or its own replacement of that global.
function frameworkNow(): number {
  return globalOverridesStorage.exit(() => Date.now());
}

// The framework's own scheduler needs setTimeout even when running inside a
// transaction context where setTimeout is disallowed for user code. Exit the
// override store before reading globalThis.setTimeout so we get the underlying
// value (which honors vitest fake timers, since those replace the proxy
// target rather than entering an ALS context). Registering the timer outside
// the store also means the callback doesn't inherit the scheduling function's
// overrides. Unlike `realSetTimeout`, this is fake-timer aware, so
// scheduled functions fire when a test advances timers.
function frameworkSetTimeout(
  cb: (...args: unknown[]) => void,
  ms?: number,
): ReturnType<typeof setTimeout> {
  return globalOverridesStorage.exit(() => globalThis.setTimeout(cb, ms));
}

// setTimeout fires after 1 ms when given a delay above 2^31-1 ms (about 24.8
// days), so wait in steps of at most that long. Count the remaining delay down
// from the timers instead of re-reading the clock, so it always runs out (even
// if Date isn't faked) and long delays follow fake-clock jumps the same way
// short ones do.
const MAX_TIMER_DELAY_MS = 2 ** 31 - 1;

function frameworkSetLongTimeout(cb: () => void, ms: number): void {
  if (ms <= MAX_TIMER_DELAY_MS) {
    frameworkSetTimeout(cb, ms);
    return;
  }
  frameworkSetTimeout(
    () => frameworkSetLongTimeout(cb, ms - MAX_TIMER_DELAY_MS),
    MAX_TIMER_DELAY_MS,
  );
}

// Globals that the real Convex runtime does not provide inside queries and
// mutations (transactions). Reading them is fine; calling them throws. Handlers
// can assign to `globalThis.fetch` etc. — writes land
// in the per-call ALS override map and replace the sentinel for that call.
function disallowedInTransaction(name: string): (...args: unknown[]) => never {
  return () => {
    throw new Error(
      `\`${name}\` is not supported in Convex queries or mutations. ` +
        `Move this code to an action; a mutation can start one with ` +
        `\`ctx.scheduler.runAfter(0, ...)\`.`,
    );
  };
}

function transactionGlobalOverrides(): GlobalOverrides {
  const BaseDate = globalOverridesStorage.exit(() => Date);
  const time = getTransactionManager().getTime();
  const now = () => time;
  return {
    Date: new Proxy(BaseDate, {
      get(target, property, receiver) {
        return property === "now"
          ? now
          : Reflect.get(target, property, receiver);
      },
      construct(target, args, newTarget) {
        return Reflect.construct(
          target,
          args.length === 0 ? [time] : args,
          newTarget,
        );
      },
      apply() {
        return new BaseDate(time).toString();
      },
    }),
    fetch: disallowedInTransaction("fetch"),
    setTimeout: disallowedInTransaction("setTimeout"),
    clearTimeout: disallowedInTransaction("clearTimeout"),
    setInterval: disallowedInTransaction("setInterval"),
    clearInterval: disallowedInTransaction("clearInterval"),
  };
}

// Remember every installed getter/setter pair, including older pairs that
// vi.unstubAllGlobals may restore. Weak references let unused pairs be collected.
const globalProxySetters = new WeakMap<
  () => unknown,
  (value: unknown) => void
>();

// Rewrap tracked globals replaced by test setup, preserving the replacement as
// the default outside handlers. Keep these accessors installed between calls:
// removing them when one async handler finishes would affect overlapping calls.
function installGlobalProxies() {
  const g = globalThis as Record<string, unknown>;

  for (const key of PATCHABLE_GLOBALS) {
    if (!(key in g)) continue;
    const descriptor = Object.getOwnPropertyDescriptor(g, key);
    const installedSetter =
      // eslint-disable-next-line @typescript-eslint/unbound-method -- Compare accessor identity without calling it.
      descriptor?.get && globalProxySetters.get(descriptor.get);
    if (installedSetter && installedSetter === descriptor.set) continue;
    // Some environments or test setups make globals non-configurable.
    // Those properties cannot be replaced with our accessors, even if writable.
    if (descriptor?.configurable === false) continue;

    // Resolve inherited properties without evaluating getters during installation.
    let originalDescriptor = descriptor;
    for (
      let prototype = Object.getPrototypeOf(g);
      !originalDescriptor && prototype;
      prototype = Object.getPrototypeOf(prototype)
    ) {
      originalDescriptor = Object.getOwnPropertyDescriptor(prototype, key);
    }
    if (!originalDescriptor) continue;

    // Each installation owns a descriptor copy. Data properties use its value
    // as mutable backing state; accessors delegate on each read/write with the
    // global receiver and the reader's current context. Never read g[key] from
    // our getter, which would recurse. Keeping older copies separate also lets
    // vi.unstubAllGlobals restore the default from before a stub was installed.
    const defaultDescriptor = originalDescriptor;
    const get = () => {
      const store = globalOverridesStorage.getStore();
      if (store && key in store) return store[key];
      return "value" in defaultDescriptor
        ? defaultDescriptor.value
        : defaultDescriptor.get?.call(g);
    };
    const set = (value: unknown) => {
      const store = globalOverridesStorage.getStore();
      if (store) {
        store[key] = value;
      } else if ("value" in defaultDescriptor && defaultDescriptor.writable) {
        defaultDescriptor.value = value;
      } else if (defaultDescriptor.set) {
        defaultDescriptor.set.call(g, value);
      } else {
        throw new TypeError(`Cannot assign to read only global '${key}'`);
      }
    };

    try {
      Object.defineProperty(g, key, {
        get,
        set,
        configurable: true,
        enumerable: descriptor?.enumerable ?? false,
      });
      globalProxySetters.set(get, set);
    } catch {
      // Some environments may prevent replacing a global property.
    }
  }
}

/**
 * We use this wrapper every time we run user-provided code. Even though we
 * already install global proxies when `convexTest()` is first called, they can
 * be removed by changes we can't intercept (`delete`, `Object.defineProperty`,
 * `vi.stubGlobal`…). Re-installing them before every handler repairs isolation
 * after such changes.
 */
function runWithGlobalOverrides<T>(
  overrides: GlobalOverrides,
  handler: () => T,
) {
  installGlobalProxies();
  return globalOverridesStorage.run(overrides, handler);
}

// Install a permanent global proxy so the Convex runtime's
// `Convex.syscall` / `Convex.asyncSyscall` / `Convex.jsSyscall`
// always delegate to the current test's ALS context.
// This avoids writing per-test state to the global.
let _globalProxyInstalled = false;
function ensureGlobalProxy() {
  if (_globalProxyInstalled) return;
  _globalProxyInstalled = true;
  installGlobalProxies();
  (global as unknown as { Convex: ConvexGlobal }).Convex = {
    get syscall() {
      return getConvexGlobal().syscall;
    },
    get asyncSyscall() {
      return getConvexGlobal().asyncSyscall;
    },
    get jsSyscall() {
      return getConvexGlobal().jsSyscall;
    },
  } as ConvexGlobal;
}

// Per-test scheduler state: tracks executions of scheduled functions that
// have been fired (their setTimeout callback has run) but haven't yet
// settled. Pending timer count is owned by the Rust engine.
class Scheduler {
  private _inFlight: Set<Promise<void>> = new Set();

  constructor(private readonly _handleId: number) {}

  timerFired() {
    callRust("schedulerTimerFired", { handleId: this._handleId });
  }

  anyPendingTimers(): boolean {
    return (
      callRust<{ pendingTimers: number }>("schedulerStatus", {
        handleId: this._handleId,
      }).pendingTimers > 0
    );
  }

  add(promise: Promise<void>) {
    this._inFlight.add(promise);
  }

  finish(promise: Promise<void>) {
    this._inFlight.delete(promise);
  }

  anyFunctionsRunning(): boolean {
    return this._inFlight.size > 0;
  }

  async finishInProgressScheduledFunctions(): Promise<void> {
    while (this._inFlight.size > 0) {
      await Promise.all(this._inFlight);
    }
  }
}

class TransactionManager {
  // Serializes top-level transactions in JS while Rust owns all DB write
  // stacks, metrics layers, commit timestamps, and snapshot state.
  private _waitOnCurrentFunction: Promise<void> | null = null;
  private _markTransactionDone: (() => void) | null = null;
  // Milliseconds pinned at top-level transaction start, shared by nested calls.
  private _udfTime: number | null = null;

  constructor(private readonly _handleId: number) {}

  async begin(
    isNested: boolean,
    transactionLimits?: Partial<TransactionMetrics>,
  ) {
    if (!isNested) {
      while (this._waitOnCurrentFunction !== null) {
        await this._waitOnCurrentFunction;
      }
      this._waitOnCurrentFunction = new Promise((resolve) => {
        this._markTransactionDone = resolve;
      });
    }
    let udfTime: number;
    try {
      ({ udfTime } = callRust<{ udfTime: number }>("beginTransaction", {
        handleId: this._handleId,
        isNested,
        nowMs: frameworkNow(),
        transactionLimits: transactionLimits ?? null,
      }));
    } catch (e) {
      if (!isNested) {
        const markDone = this._markTransactionDone;
        this._waitOnCurrentFunction = null;
        this._markTransactionDone = null;
        markDone?.();
      }
      throw e;
    }
    if (!isNested) {
      this._udfTime = udfTime;
    }
  }

  isInTransaction() {
    return this._waitOnCurrentFunction !== null;
  }

  isInCurrentTransaction(): boolean {
    for (
      let lock = nestedTxStorage.getStore();
      lock !== undefined;
      lock = lock.parent
    ) {
      if (lock.transactionManager === this && lock.transactionActive) {
        return true;
      }
    }
    return false;
  }

  getTime(): number {
    if (this._udfTime === null) {
      throw new Error("Transaction not started");
    }
    return this._udfTime;
  }

  // Returns the transaction's commit timestamp in Convex wire JSON, or null
  // for a nested commit.
  commit(isNested: boolean): JSONValue | null {
    const { commitTs } = callRust<{ commitTs: JSONValue | null }>(
      "commitTransaction",
      {
        handleId: this._handleId,
        isNested,
        nowMs: frameworkNow(),
      },
    );
    this._endTransaction(isNested);
    return commitTs;
  }

  rollback(isNested: boolean) {
    callRust("rollbackTransaction", {
      handleId: this._handleId,
      isNested,
    });
    this._endTransaction(isNested);
  }

  _endTransaction(isNested: boolean) {
    if (this._markTransactionDone === null) {
      throw new Error("Transaction not started");
    }
    if (!isNested) {
      this._udfTime = null;
      this._waitOnCurrentFunction = null;
      this._markTransactionDone();
      this._markTransactionDone = null;
    }
  }

  stashWrites(): void {
    callRust("stashWrites", { handleId: this._handleId });
  }

  restoreWrites(): void {
    callRust("restoreWrites", { handleId: this._handleId });
  }
}

/**
 * Call this function at the start of each of your tests.
 *
 * @param schema The default export from your "schema.ts" file.
 * @param modules If you have a custom `functions` path
 *     in convex.json, provide the function modules map by calling
 *     `import.meta.glob("./**\/*.*s")` from a file at the root of
 *     your Convex functions directory.
 * @returns an object which is by convention stored in the `t` variable
 *   and which provides methods for exercising your Convex functions.
 */
export function convexTest<Schema extends GenericSchema>(
  schema?: SchemaDefinition<Schema, boolean>,
  // For example `import.meta.glob("./**/*.*s")`
  modules?: Record<string, () => Promise<any>>,
): TestConvex<SchemaDefinition<Schema, boolean>>;
/**
 * Call this function at the start of each of your tests.
 *
 * @param options An optional configuration object with:
 *   - `schema`: The default export from your "schema.ts" file.
 *   - `modules`: If you have a custom `functions` path
 *     in convex.json, provide the function modules map by calling
 *     `import.meta.glob("./**\/*.*s")` from a file at the root of
 *     your Convex functions directory.
 *   - `transactionLimits`: Configure per-transaction bandwidth limits.
 *     - `false` (default): limits are not enforced
 *     - `true` or `{}`: enforce default Convex limits
 *     - `{ bytesRead: 1024 }`: override specific limits
 *
 * Regardless of `transactionLimits`, a query may only call `.paginate()` once,
 * including nested query calls and component calls. Mutations may paginate
 * multiple times and call multiple queries that each paginate once.
 *
 * @returns an object which is by convention stored in the `t` variable
 *   and which provides methods for exercising your Convex functions.
 *
 * @example
 * const t = convexTest({ schema });
 * const t = convexTest({ schema, modules });
 */
export function convexTest<Schema extends GenericSchema>(options: {
  schema?: SchemaDefinition<Schema, boolean>;
  /** For example `import.meta.glob("./**\/*.*s")` */
  modules?: Record<string, () => Promise<any>>;
  transactionLimits?: Partial<TransactionMetrics> | boolean;
}): TestConvex<SchemaDefinition<Schema, boolean>>;
export function convexTest<Schema extends GenericSchema>(
  schemaOrOptions?:
    | SchemaDefinition<Schema, boolean>
    | {
        schema?: SchemaDefinition<Schema, boolean>;
        modules?: Record<string, () => Promise<any>>;
        transactionLimits?: Partial<TransactionMetrics> | boolean;
      },
  modules?: Record<string, () => Promise<any>>,
): TestConvex<SchemaDefinition<Schema, boolean>> {
  let schema: SchemaDefinition<Schema, boolean> | undefined = undefined;
  let limitsConfig: Partial<TransactionMetrics> | boolean = false;

  // Detect legacy API by checking for schema's "tables" property
  function isSchemaDefinition(
    schemaOrOptions: unknown,
  ): schemaOrOptions is SchemaDefinition<Schema, boolean> {
    return (
      schemaOrOptions !== null &&
      typeof schemaOrOptions === "object" &&
      "tables" in schemaOrOptions &&
      typeof (schemaOrOptions as any).tables === "object"
    );
  }

  if (schemaOrOptions === undefined) {
    // convexTest() - no arguments
  } else if (isSchemaDefinition(schemaOrOptions)) {
    // convexTest(schema, modules?)
    schema = schemaOrOptions;
  } else {
    // convexTest({ schema?, modules?, transactionLimits? })
    const opts = schemaOrOptions;
    schema = opts.schema;
    modules = opts.modules;
    limitsConfig = opts.transactionLimits ?? false;
  }

  return createConvexTest(schema, moduleCache(modules), limitsConfig);
}

function createConvexTest<SchemaDef extends SchemaDefinition<any, boolean>>(
  schema: SchemaDef | undefined,
  modules: ComponentInfo["modules"],
  limitsConfig: Partial<TransactionMetrics> | boolean,
): TestConvex<SchemaDef> {
  const { handleId } = callRust<{ handleId: number }>("createInstance", {
    schema: exportSchemaForRust(schema ?? null),
    limitsConfig,
  });
  const convexGlobal: ConvexGlobal = {
    handleId,
    components: {
      [ROOT_COMPONENT_PATH]: {
        modules,
      },
    },
    transactionManager: new TransactionManager(handleId),
    scheduler: new Scheduler(handleId),
    syscall: syscallImpl(),
    asyncSyscall: asyncSyscallImpl(),
    jsSyscall: jsSyscallImpl(),
    deploymentJwtKey: null,
  };
  instanceCleanupRegistry?.register(convexGlobal, handleId);
  ensureGlobalProxy();

  // Wrap all function properties to run within this test's ALS context.
  function wrapInContext<T extends Record<string, unknown>>(obj: T): T {
    const result = {} as any;
    for (const key of Object.keys(obj)) {
      const val = (obj as any)[key];
      result[key] =
        typeof val === "function"
          ? (...args: any[]) =>
              convexGlobalStorage.run(convexGlobal, () => val(...args))
          : val;
    }
    return result;
  }

  function registerComponent<ComponentApi = unknown>(
    componentPath: string,
    schema: SchemaDefinition<GenericSchema, boolean>,
    glob: Record<string, () => Promise<any>>,
  ) {
    callRust("registerComponent", {
      handleId,
      componentPath,
      schema: exportSchemaForRust(schema),
    });
    const componentInfo = {
      modules: moduleCache(glob),
    };
    convexGlobal.components[componentPath] = componentInfo;
    return componentsGeneric()[componentPath] as unknown as ComponentApi;
  }

  // Each accessor is immutable: `withIdentity` and `withRequestMetadata`
  // return a new one, keeping what the other method configured, so they can be
  // called in either order.
  function testAccessor(auth: AuthFake, requestOptions: RequestOptions): any {
    return {
      ...wrapInContext(withAuth(auth, requestOptions)),
      jwks: () => convexGlobalStorage.run(convexGlobal, deploymentJwks),
      withIdentity(identity: Partial<UserIdentity>) {
        const entries: [string, unknown][] = [];
        for (const [k, v] of Object.entries(identity)) {
          if (v !== undefined) {
            entries.push([k, v]);
          }
        }
        const { identity: fullIdentity, token } = callRust<{
          identity: Record<string, any>;
          token: string;
        }>("synthesizeIdentity", {
          entries,
          rawIdentityJson: JSON.stringify(identity),
        });
        return testAccessor(new AuthFake(fullIdentity, token), requestOptions);
      },
      withRequestMetadata(
        metadata: Partial<Pick<RequestMetadata, "ip" | "userAgent">>,
      ) {
        return testAccessor(auth, {
          ip: metadata.ip ?? null,
          userAgent: metadata.userAgent ?? null,
        });
      },
    };
  }

  return {
    ...testAccessor(new AuthFake(), DEFAULT_REQUEST_OPTIONS),
    registerComponent,
  };
}

// Capture before fake timers are installed.
const realSetTimeout = globalThis.setTimeout.bind(globalThis);
const realClearTimeout = globalThis.clearTimeout.bind(globalThis);

function yieldThroughRealTimers(): Promise<void> {
  return new Promise<void>((r) => realSetTimeout(r, 0));
}

function withAuth(
  auth: AuthFake = authStorage.getStore() ?? new AuthFake(),
  requestOptions: RequestOptions = DEFAULT_REQUEST_OPTIONS,
) {
  // Auth doesn't propagate across component boundaries.
  function authForComponent(componentPath: string) {
    const ctx = executionContextStorage.getStore();
    const isCrossComponent =
      ctx !== undefined && componentPath !== ctx.componentPath;
    return isCrossComponent ? new AuthFake() : auth;
  }

  // Nested calls, including calls into components, run as part of the request
  // that triggered the outermost function, so they share its metadata.
  function requestMetadataForExecution(): RequestMetadataFake {
    return (
      requestMetadataStorage.getStore() ?? {
        ip: requestOptions.ip,
        userAgent: requestOptions.userAgent,
        requestId: newRequestId(),
        scheduledFunctionId: null,
        authToken: auth.token,
      }
    );
  }

  const runMutationWithHandler = async <T>(
    handler: (ctx: any, args: any) => T,
    args: any,
    extraCtx: any = {},
    functionPath: FunctionPath,
    isNested: boolean,
    transactionLimits?: Partial<TransactionMetrics>,
    isInternal = false,
    validateResult?: (result: unknown) => void,
  ): Promise<T> => {
    // The wrapper decides what `ctx.meta.getFunctionMetadata()` reports as the
    // function's visibility, so match how the function was registered.
    const m = (isInternal ? internalMutationGeneric : mutationGeneric)({
      handler: (ctx: any, a: any) => {
        const testCtx = {
          ...ctx,
          auth: mutationAuth(authStorage.getStore() ?? auth),
          ...extraCtx,
        };
        return runWithGlobalOverrides(transactionGlobalOverrides(), () =>
          handler(testCtx, a),
        );
      },
    });
    const transactionManager = getTransactionManager();

    const authForChild = authForComponent(functionPath.componentPath);

    const parentCtx = executionContextStorage.getStore();
    const childCtx: ExecutionContext = {
      componentPath: functionPath.componentPath,
      udfPath: functionPath.udfPath,
      udfType: "mutation",
      depth: (parentCtx?.depth ?? 0) + 1,
    };
    const requestMetadata = requestMetadataForExecution();

    await transactionManager.begin(isNested, transactionLimits);
    const childLock = new NestedLock(
      transactionManager,
      nestedTxStorage.getStore(),
    );
    try {
      const invokeRaw = () =>
        (
          m as unknown as {
            invokeMutation: (args: string) => Promise<string>;
          }
        ).invokeMutation(JSON.stringify(convexToJson([parseArgs(args)])));
      const invokeInContext = () =>
        executionContextStorage.run(childCtx, () =>
          requestMetadataStorage.run(requestMetadata, () =>
            authStorage.run(authForChild, invokeRaw),
          ),
        );

      const rawResult = await nestedTxStorage.run(childLock, invokeInContext);
      const parsedRaw = JSON.parse(rawResult);
      const result = jsonToConvex(parsedRaw);
      // Like the backend, a return value that fails validation rolls back
      // the mutation's writes.
      validateResult?.(result);

      const commitTsJson = transactionManager.commit(isNested);
      if (commitTsJson === null) {
        return result as T;
      }
      const resolvedJson = callRust<JSONValue>("resolveCommittedValue", {
        value: parsedRaw,
        commitTs: commitTsJson,
      });
      return jsonToConvex(resolvedJson) as T;
    } catch (e) {
      transactionManager.rollback(isNested);
      throw deserializeConvexErrorData(e);
    } finally {
      childLock.transactionActive = false;
    }
  };

  // Shared helper to run a query with a given handler and transaction context.
  // Used by both queryFromPath (for function references) and inline queries.
  // Callers are responsible for acquiring the nested lock when nested.
  const runQueryWithHandler = async <T>(
    handler: (ctx: any, args: any) => T,
    args: any,
    functionPath: FunctionPath,
    isNested: boolean,
    transactionLimits?: Partial<TransactionMetrics>,
    isInternal = false,
  ): Promise<T> => {
    const q = (isInternal ? internalQueryGeneric : queryGeneric)({
      handler: (ctx: any, a: any) => {
        const testCtx = { ...ctx, auth: authStorage.getStore() ?? auth };
        return runWithGlobalOverrides(transactionGlobalOverrides(), () =>
          handler(testCtx, a),
        );
      },
    });
    const transactionManager = getTransactionManager();

    const authForChild = authForComponent(functionPath.componentPath);

    const parentCtx = executionContextStorage.getStore();
    const childCtx: ExecutionContext = {
      componentPath: functionPath.componentPath,
      udfPath: functionPath.udfPath,
      udfType: "query",
      depth: (parentCtx?.depth ?? 0) + 1,
      pagination: (isNested && parentCtx?.pagination) || { calls: 0 },
    };
    const requestMetadata = requestMetadataForExecution();

    await transactionManager.begin(isNested, transactionLimits);
    const childLock = new NestedLock(
      transactionManager,
      nestedTxStorage.getStore(),
    );
    try {
      const invokeRaw = () =>
        (
          q as unknown as { invokeQuery: (args: string) => Promise<string> }
        ).invokeQuery(JSON.stringify(convexToJson([parseArgs(args)])));
      const invokeInContext = () =>
        executionContextStorage.run(childCtx, () =>
          requestMetadataStorage.run(requestMetadata, () =>
            authStorage.run(authForChild, invokeRaw),
          ),
        );

      const rawResult = await nestedTxStorage.run(childLock, invokeInContext);
      const parsedRaw = JSON.parse(rawResult);
      const result = jsonToConvex(parsedRaw);
      if (
        !isNested &&
        callRust<boolean>("hasPendingValues", { value: parsedRaw })
      ) {
        throw new Error(
          `Function ${functionPath.udfPath} return value invalid: queries ` +
            `cannot return an unresolved placeholder value.`,
        );
      }
      return result as T;
    } catch (e) {
      throw deserializeConvexErrorData(e);
    } finally {
      childLock.transactionActive = false;
      transactionManager.rollback(isNested);
    }
  };

  // Shared helper to run an action with a given handler
  // Used by both actionFromPath (for function references) and inline actions
  const runActionWithHandler = async <T>(
    handler: (ctx: any, args: any) => T,
    args: any,
    functionPath: FunctionPath,
    ctxRunQuery: any,
    ctxRunMutation: any,
    ctxRunAction: any,
    isInternal = false,
  ): Promise<T> => {
    const a = (isInternal ? internalActionGeneric : actionGeneric)({
      handler: (ctx: any, innerArgs: any) => {
        const testCtx = {
          ...ctx,
          runQuery: ctxRunQuery,
          runMutation: ctxRunMutation,
          runAction: ctxRunAction,
          auth: authStorage.getStore() ?? auth,
        };
        return runWithGlobalOverrides({}, () => handler(testCtx, innerArgs));
      },
    });
    const authForChild = authForComponent(functionPath.componentPath);
    const parentCtx = executionContextStorage.getStore();
    const childCtx: ExecutionContext = {
      componentPath: functionPath.componentPath,
      udfPath: functionPath.udfPath,
      udfType: "action",
      depth: (parentCtx?.depth ?? 0) + 1,
    };
    const requestMetadata = requestMetadataForExecution();
    return await executionContextStorage.run(childCtx, async () => {
      try {
        const rawResult = await requestMetadataStorage.run(
          requestMetadata,
          () =>
            authStorage.run(authForChild, () =>
              (
                a as unknown as {
                  invokeAction: (
                    requestId: string,
                    args: string,
                  ) => Promise<string>;
                }
              ).invokeAction(
                requestMetadata.requestId,
                JSON.stringify(convexToJson([parseArgs(args)])),
              ),
            ),
        );
        return jsonToConvex(JSON.parse(rawResult)) as T;
      } catch (e) {
        throw deserializeConvexErrorData(e);
      }
    });
  };

  const byTypeWithPath = {
    queryFromPath: async (
      functionPath: FunctionPath,
      args: any,
      transactionLimits?: Partial<TransactionMetrics>,
    ) => {
      const parentLock = nestedTxStorage.getStore() ?? null;
      const isNested = parentLock !== null;
      if (parentLock) {
        await parentLock.acquire();
      }
      try {
        const resolved = await resolveFunction(functionPath, "query");
        validateFunctionArgs(
          resolved.args,
          args ?? {},
          resolved.functionPath,
          isNested,
        );

        const result = await runQueryWithHandler(
          resolved.handler,
          args,
          resolved.functionPath,
          isNested,
          transactionLimits,
          resolved.isInternal,
        );
        validateReturnValue(
          resolved.returns,
          result,
          "query",
          resolved.functionPath,
        );
        return result;
      } finally {
        if (parentLock) {
          parentLock.release();
        }
      }
    },

    snapshotQueryFromPath: async (
      functionPath: FunctionPath,
      args: any,
      transactionLimits?: Partial<TransactionMetrics>,
    ) => {
      const parentLock = nestedTxStorage.getStore() ?? null;
      if (parentLock) {
        await parentLock.acquire();
      }
      // Stash pending writes so the query only sees committed state.
      const transactionManager = getTransactionManager();
      transactionManager.stashWrites();
      try {
        const resolved = await resolveFunction(functionPath, "query");
        validateFunctionArgs(
          resolved.args,
          args ?? {},
          resolved.functionPath,
          // Only reachable from inside a mutation.
          /* allowPendingValues */ true,
        );

        const result = await runQueryWithHandler(
          resolved.handler,
          args,
          resolved.functionPath,
          // isNested=true to avoid re-acquiring the top-level lock
          // (we're inside a mutation that already holds it).
          /* isNested */ true,
          transactionLimits,
          resolved.isInternal,
        );
        validateReturnValue(
          resolved.returns,
          result,
          "query",
          resolved.functionPath,
        );
        return result;
      } finally {
        transactionManager.restoreWrites();
        if (parentLock) {
          parentLock.release();
        }
      }
    },

    mutationFromPath: async (
      functionPath: FunctionPath,
      args: any,
      transactionLimits?: Partial<TransactionMetrics>,
    ): Promise<Value> => {
      const parentLock = nestedTxStorage.getStore() ?? null;
      const isNested = parentLock !== null;
      if (parentLock) {
        await parentLock.acquire();
      }
      try {
        const resolved = await resolveFunction(functionPath, "mutation");
        validateFunctionArgs(
          resolved.args,
          args ?? {},
          resolved.functionPath,
          isNested,
        );

        return await runMutationWithHandler(
          resolved.handler,
          args,
          {},
          resolved.functionPath,
          isNested,
          transactionLimits,
          resolved.isInternal,
          (result) =>
            validateReturnValue(
              resolved.returns,
              result,
              "mutation",
              resolved.functionPath,
            ),
        );
      } finally {
        if (parentLock) {
          parentLock.release();
        }
      }
    },

    actionFromPath: async (functionPath: FunctionPath, args: any) => {
      const resolved = await resolveFunction(functionPath, "action");
      // An action runs outside any transaction.
      validateFunctionArgs(
        resolved.args,
        args ?? {},
        resolved.functionPath,
        /* allowPendingValues */ false,
      );

      const result = await runActionWithHandler(
        resolved.handler,
        args,
        resolved.functionPath,
        byTypeWithPath.runQuery,
        byTypeWithPath.runMutation,
        byTypeWithPath.runAction,
        resolved.isInternal,
      );
      validateReturnValue(
        resolved.returns,
        result,
        "action",
        resolved.functionPath,
      );
      return result;
    },
    runQuery: async (
      functionReference: FunctionReference<any, any, any, any>,
      args: any,
    ) => {
      const functionPath = getFunctionPathFromReference(functionReference);
      return await byTypeWithPath.queryFromPath(functionPath, args);
    },
    runMutation: async (
      functionReference: FunctionReference<any, any, any, any>,
      args: any,
    ) => {
      const functionPath = getFunctionPathFromReference(functionReference);
      return await byTypeWithPath.mutationFromPath(functionPath, args);
    },
    runAction: async (
      functionReference: FunctionReference<any, any, any, any>,
      args: any,
    ) => {
      const functionPath = getFunctionPathFromReference(functionReference);
      return await byTypeWithPath.actionFromPath(functionPath, args);
    },
  };

  const byType = {
    query: async (functionReferenceOrHandler: any, args?: any) => {
      if (typeof functionReferenceOrHandler === "function") {
        return await runQueryWithHandler(
          functionReferenceOrHandler,
          args ?? {},
          { componentPath: getCurrentComponentPath(), udfPath: "inline" },
          /* isNested */ false,
        );
      }
      const functionPath = getFunctionPathFromReference(
        functionReferenceOrHandler,
      );
      return await byTypeWithPath.queryFromPath(functionPath, args);
    },

    mutation: async (
      functionReferenceOrHandler: any,
      args?: any,
    ): Promise<Value> => {
      if (typeof functionReferenceOrHandler === "function") {
        return await runMutationWithHandler(
          functionReferenceOrHandler,
          args ?? {},
          /* extraCtx */ {},
          { componentPath: getCurrentComponentPath(), udfPath: "inline" },
          /* isNested */ false,
        );
      }
      const functionPath = getFunctionPathFromReference(
        functionReferenceOrHandler,
      );
      return await byTypeWithPath.mutationFromPath(functionPath, args);
    },

    action: async (functionReferenceOrHandler: any, args?: any) => {
      if (typeof functionReferenceOrHandler === "function") {
        return await runActionWithHandler(
          functionReferenceOrHandler,
          args ?? {},
          { componentPath: getCurrentComponentPath(), udfPath: "inline" },
          byTypeWithPath.runQuery,
          byTypeWithPath.runMutation,
          byTypeWithPath.runAction,
        );
      }
      const functionPath = getFunctionPathFromReference(
        functionReferenceOrHandler,
      );
      return await byTypeWithPath.actionFromPath(functionPath, args);
    },
  };
  const run = async <T>(
    componentPath: string,
    handler: (ctx: any) => T,
  ): Promise<T> => {
    // Grab StorageActionWriter from action ctx
    const a = actionGeneric({
      handler: async (ctx: GenericActionCtx<any>) => {
        return await runMutationWithHandler(
          handler,
          {},
          {
            storage: ctx.storage,
            // ActionCtx support was added in 0.0.40, removed in 0.0.41, should be added back in the future.
            // runAction: ctx.runAction.bind(ctx),
            // vectorSearch: ctx.vectorSearch.bind(ctx),
          },
          // Fake mutation path.
          {
            componentPath,
            udfPath: "custom",
          },
          false,
        );
      },
    });
    const requestMetadata = requestMetadataForExecution();
    try {
      const rawResult = await requestMetadataStorage.run(requestMetadata, () =>
        (
          a as unknown as {
            invokeAction: (requestId: string, args: string) => Promise<string>;
          }
        ).invokeAction(
          requestMetadata.requestId,
          JSON.stringify(convexToJson([{}])),
        ),
      );
      return jsonToConvex(JSON.parse(rawResult)) as T;
    } catch (e) {
      throw deserializeConvexErrorData(e);
    }
  };
  return {
    ...byType,
    ...byTypeWithPath,

    runInComponent: run,
    run: async <T>(handler: (ctx: any) => T) => {
      return await run(getCurrentComponentPath(), handler);
    },

    fun: async (functionPath: FunctionPath, args: any) => {
      const { func } = await resolveFunction(functionPath, "any");
      if (func.isQuery) {
        return await byTypeWithPath.queryFromPath(functionPath, args);
      }
      if (func.isMutation) {
        return await byTypeWithPath.mutationFromPath(functionPath, args);
      }
      if (func.isAction) {
        return await byTypeWithPath.actionFromPath(functionPath, args);
      }
    },

    fetch: async (path: string, init?: RequestInit) => {
      const router: HttpRouter = (await getModules()("http"))["default"];
      if (!path.startsWith("/")) {
        throw new Error(`Path given to \`t.fetch\` must start with a \`/\``);
      }
      const url = new URL(`https://some.convex.site${path}`);
      const found = router.lookup(url.pathname, init?.method ?? ("GET" as any));
      if (!found) {
        return new Response(`No HttpAction routed for ${url.pathname}`, {
          status: 404,
        });
      }
      const [func] = found;
      const a = httpActionGeneric((ctx: any, a: any) => {
        const testCtx = {
          ...ctx,
          runQuery: byType.query,
          runMutation: byType.mutation,
          runAction: byType.action,
          auth,
        };
        return runWithGlobalOverrides({}, () => getHandler(func)(testCtx, a));
      });
      const httpCtx: ExecutionContext = {
        componentPath: getCurrentComponentPath(),
        udfPath: "http",
        udfType: "http",
        depth: 0,
      };
      // The request's headers are not inspected: like the identity, the IP and
      // the user agent are configured on the test accessor.
      const requestMetadata = requestMetadataForExecution();
      const response = await executionContextStorage.run(httpCtx, () =>
        requestMetadataStorage.run(requestMetadata, () =>
          (
            a as unknown as {
              invokeHttpAction: (request: Request) => Promise<Response>;
            }
          ).invokeHttpAction(new Request(url, init)),
        ),
      );
      return response;
    },

    finishInProgressScheduledFunctions: (): Promise<void> =>
      getConvexGlobal().scheduler.finishInProgressScheduledFunctions(),

    finishAllScheduledFunctions: async (
      advanceTimers: () => void,
      maxIterations: number = 100,
    ): Promise<void> => {
      // Wait for all scheduled functions to finish, advancing time in between
      // each function.
      // Stop after a fixed number of iterations to avoid infinite loops.
      const { scheduler } = getConvexGlobal();
      const originalSetTimeout = globalOverridesStorage.exit(
        () => globalThis.setTimeout,
      );
      const advanceTimersIfActive = () => {
        const currentSetTimeout = globalOverridesStorage.exit(
          () => globalThis.setTimeout,
        );
        if (currentSetTimeout !== originalSetTimeout) {
          throw new Error(
            "finishAllScheduledFunctions: timers were restored or replaced " +
              "while waiting for scheduled functions.",
          );
        }
        advanceTimers();
      };
      // A function scheduled while real timers were active sits on a real
      // setTimeout that advanceTimers (fake timers) cannot fire. If it has
      // already expired it fires within a few real event loop turns, so
      // yield and re-check before concluding there is nothing left to run.
      // If it still hasn't fired after this many consecutive idle turns,
      // its scheduled time hasn't arrived on the real clock and it can
      // never run during this test, so it is skipped, matching the
      // behavior before the in-memory scheduler existed.
      const maxIdleTurns = 20;
      let idleTurns = 0;
      for (let i = 0; i < maxIterations; i++) {
        advanceTimersIfActive();
        if (!scheduler.anyFunctionsRunning()) {
          if (!scheduler.anyPendingTimers() || idleTurns >= maxIdleTurns) {
            return;
          }
          idleTurns += 1;
          await yieldThroughRealTimers();
          continue;
        }
        idleTurns = 0;
        // Advance timers while waiting for scheduled functions to finish.
        // Stop if teardown restores or replaces the clock.
        let timer: ReturnType<typeof setTimeout> | undefined;
        try {
          await new Promise<void>((resolve, reject) => {
            const pump = () => {
              try {
                advanceTimersIfActive();
                timer = realSetTimeout(pump, 0);
              } catch (error) {
                // Preserve the value thrown by advanceTimers.
                // eslint-disable-next-line @typescript-eslint/prefer-promise-reject-errors
                reject(error);
              }
            };
            void scheduler
              .finishInProgressScheduledFunctions()
              .then(resolve, reject);
            pump();
          });
        } finally {
          realClearTimeout(timer);
        }
      }
      throw new Error(
        "finishAllScheduledFunctions: too many iterations. " +
          "Check for infinitely recursive scheduled functions, " +
          "or increase maxIterations.",
      );
    },
  };
}

function parseArgs(
  args: Record<string, Value> | undefined,
): Record<string, Value> {
  if (args === undefined) {
    return {};
  }
  if (!isSimpleObject(args)) {
    throw new Error(
      `The arguments to a Convex function must be an object. Received: ${
        args as any
      }`,
    );
  }
  return args;
}

function validateFunctionArgs(
  argsValidator: ValidatorJSON,
  args: any,
  functionPath: FunctionPath,
  allowPendingValues: boolean,
) {
  const encodedArgs = valueToValidationJson(args);
  if (
    !allowPendingValues &&
    callRust<boolean>("hasPendingValues", { value: encodedArgs })
  ) {
    throw new Error(
      `Invalid arguments for "${functionPath.udfPath}": an unresolved ` +
        `placeholder value can only be passed to a query or mutation ` +
        `called from a mutation`,
    );
  }
  callRust("validateValue", {
    validator: argsValidator,
    value: encodedArgs,
    resolvePending: true,
  });
}

function validateReturnValue(
  returnsValidator: ValidatorJSON | null,
  result: any,
  functionType: "query" | "mutation" | "action",
  functionPath: FunctionPath,
) {
  if (returnsValidator !== null) {
    try {
      callRust("validateValue", {
        validator: returnsValidator,
        value: valueToValidationJson(result),
        resolvePending: true,
      });
    } catch (e) {
      throw new Error(
        `Return value validation failed for ${functionType} "${functionPath.udfPath}":\n${(e as Error).message}`,
        { cause: e },
      );
    }
  }
}

function createFunctionHandle(functionPath: FunctionPath) {
  return `function://${functionPath.componentPath};${functionPath.udfPath}`;
}

function parseFunctionHandle(handle: string) {
  const [componentPath, udfPath] = handle.split("function://")[1].split(";");
  return { componentPath, udfPath };
}

function getFunctionPathFromAddress(
  functionAddress:
    | { name: string; reference: undefined; functionHandle: undefined }
    | { reference: string; name: undefined; functionHandle: undefined }
    | { functionHandle: string; name: undefined; reference: undefined },
): FunctionPath {
  if (functionAddress.functionHandle !== undefined) {
    return parseFunctionHandle(functionAddress.functionHandle);
  }
  if (functionAddress.name !== undefined) {
    return {
      udfPath: functionAddress.name,
      componentPath: getCurrentComponentPath(),
    };
  }
  if (functionAddress.reference !== undefined) {
    // "_reference/childComponent/aggregate/path/to/file/functionName" -> "aggregate/path/to/file"
    const childComponentName = functionAddress.reference.split("/")[2];
    let componentPath = childComponentName;
    if (getCurrentComponentPath().length > 0) {
      componentPath = `${getCurrentComponentPath()}/${componentPath}`;
    }
    // "_reference/childComponent/aggregate/path/to/file/functionName" -> "path/to/file/functionName"
    const functionNameWithSlashes = functionAddress.reference
      .split("/")
      .slice(3)
      .join("/");
    // "path/to/file/functionName" -> "path/to/file:functionName"
    const filepath = functionNameWithSlashes.split("/").slice(0, -1).join("/");
    const functionName = functionNameWithSlashes.split("/").pop();
    return {
      udfPath: `${filepath}:${functionName}`,
      componentPath,
    };
  }
  throw new Error("Function address not supported");
}

function getFunctionPathFromReference(
  functionReference: FunctionReference<any, any, any, any>,
) {
  return getFunctionPathFromAddress(getFunctionAddress(functionReference));
}

type RegisteredFunctions = {
  query: RegisteredQuery<any, any, Value>;
  mutation: RegisteredMutation<any, any, Value>;
  action: RegisteredAction<any, any, any>;
  any: any;
};

type RegisteredFunctionKind = keyof RegisteredFunctions;

function getHandler<Args extends DefaultFunctionArgs, Returns>(
  func: RegisteredAction<any, Args, Returns>,
): (ctx: GenericActionCtx<any>, args: Args) => Promise<Returns>;
function getHandler<Args extends DefaultFunctionArgs, Returns>(
  func: RegisteredMutation<any, Args, Returns>,
): (ctx: GenericActionCtx<any>, args: Args) => Promise<Returns>;
function getHandler<Args extends DefaultFunctionArgs, Returns>(
  func: RegisteredQuery<any, Args, Returns>,
): (ctx: GenericActionCtx<any>, args: Args) => Promise<Returns>;
function getHandler(
  func: PublicHttpAction,
): (ctx: GenericActionCtx<any>, args: Request) => Promise<Response>;
function getHandler(func: any): (ctx: any, args: any) => any {
  return "_handler" in func ? func["_handler"] : func;
}

async function resolveFunction<T extends RegisteredFunctionKind>(
  functionPath: FunctionPath,
  type: T,
): Promise<{
  func: RegisteredFunctions[T];
  functionPath: FunctionPath;
  handler: (ctx: any, args: any) => any;
  returns: ValidatorJSON | null;
  args: ValidatorJSON;
  isInternal: boolean;
}> {
  // "queries/messages:list" -> ["queries/messages", "list"]
  const [modulePath, maybeExportName] = functionPath.udfPath.split(":");
  const exportName =
    maybeExportName === undefined ? "default" : maybeExportName;

  const module = await getModulesForComponent(functionPath.componentPath)(
    modulePath,
  );

  const func = module[exportName];
  if (func === undefined) {
    throw new Error(
      `Expected a Convex function exported from module "${modulePath}" as \`${exportName}\`, but there is no such export.`,
    );
  }
  const handler = getHandler(func);
  if (typeof handler !== "function") {
    throw new Error(
      `Expected a Convex function exported from module "${modulePath}" as \`${exportName}\`, but got: ${func}`,
    );
  }
  switch (type) {
    case "query":
      if (!func.isQuery) {
        throw new Error(
          `Expected a query function, but the function exported from module "${modulePath}" as \`${exportName}\` is not a query.`,
        );
      }
      break;
    case "mutation":
      if (!func.isMutation) {
        throw new Error(
          `Expected a mutation function, but the function exported from module "${modulePath}" as \`${exportName}\` is not a mutation.`,
        );
      }
      break;
    case "action":
      if (!func.isAction) {
        throw new Error(
          `Expected an action function, but the function exported from module "${modulePath}" as \`${exportName}\` is not an action.`,
        );
      }
      break;
    case "any":
      break;
    default:
      // eslint-disable-next-line @typescript-eslint/only-throw-error
      throw type satisfies never;
  }
  const args = JSON.parse(func.exportArgs()) as ValidatorJSON;
  // The real backend rejects these functions at push time, so surface the same
  // error as soon as the function is resolved.
  if (args.type !== "object" && args.type !== "any") {
    throw new Error(
      `Invalid JSON returned from ${modulePath}.js:${exportName}.exportArgs(): ` +
        `Args validator must be an object or any`,
    );
  }
  const returns = JSON.parse(func.exportReturns()) as ValidatorJSON | null;
  validateValidatorDefinition(args);
  if (returns !== null) {
    validateValidatorDefinition(returns);
  }

  const isInternal = (func as { isInternal?: boolean }).isInternal === true;

  return { func, functionPath, handler, returns, args, isInternal };
}
