/** The value of a flag, by the kind of the flag. */
interface ValueOf {
  /** Takes no value */
  switch: true;
  text: string;
  /** Separated by commas */
  list: string[];
  number: number;
  /** A number without a sign or a fraction */
  whole: number;
  /** Takes whatever comes next, even a flag of `ngpu`, and every one of them counts */
  words: string[];
}

/** All flags of `ngpu` with their kinds. A flag is of the same kind in every command that has it. */
const FLAGS = {
  // every command
  json: "switch",
  config: "text",
  "control-plane-url": "text",
  "gateway-url": "text",
  token: "text",
  "cluster-token": "text",
  help: "switch",
  // login
  email: "text",
  password: "text",
  name: "text",
  "sign-up": "switch",
  device: "switch",
  "client-id": "text",
  "poll-interval-ms": "whole",
  "timeout-sec": "whole",
  // providers
  id: "text",
  kind: "text",
  "endpoint-url": "text",
  region: "text",
  "api-key": "text",
  "aws-access-key-id": "text",
  "aws-secret-access-key": "text",
  "aws-session-token": "text",
  "s3-endpoint-url": "text",
  "s3-region": "text",
  "s3-access-key-id": "text",
  "s3-secret-access-key": "text",
  // models & speculative decoding
  file: "text",
  "s3-uri": "text",
  "hf-repo": "text",
  format: "text",
  engine: "text",
  "vram-mb": "whole",
  "context-length": "whole",
  "cache-reuse-tokens": "whole",
  "skip-seed": "switch",
  "node-agent-bin": "text",
  "spec-type": "text",
  "spec-ngram-min": "whole",
  "spec-ngram-max": "whole",
  "spec-ngram-match": "whole",
  "spec-draft-s3-uri": "text",
  "spec-draft-file": "text",
  "spec-draft-max": "whole",
  "spec-draft-min": "whole",
  "spec-draft-sampling": "text",
  "clear-spec": "switch",
  "extra-arg": "words",
  "clear-extra-args": "switch",
  // adapters & deployments
  "base-model": "text",
  "base-model-id": "text",
  "default-scale": "number",
  adapters: "list",
  model: "text",
  "model-id": "text",
  provider: "text",
  "provider-id": "text",
  "fallback-providers": "list",
  "instance-type": "text",
  "fallback-instance-types": "list",
  "min-replicas": "whole",
  "max-replicas": "whole",
  "max-concurrent": "whole",
  "max-concurrent-per-worker": "whole",
  "idle-timeout": "whole",
  "idle-timeout-sec": "whole",
  // adapt jobs & promotion gate
  "base-s3-uri": "text",
  dataset: "text",
  "dataset-s3-uri": "text",
  "output-s3-uri": "text",
  "target-quant": "text",
  quant: "text",
  chunks: "whole",
  "allow-requantize": "switch",
  epochs: "whole",
  "learning-rate": "number",
  lr: "number",
  "register-model": "text",
  status: "text",
  "job-id": "text",
  baseline: "text",
  candidate: "text",
  "max-regression-pct": "number",
  // keys & usage
  models: "list",
  org: "text",
  "key-id": "text",
  limit: "whole",
  // node join
  "node-id": "text",
  "peer-addr": "text",
  "rdma-device": "text",
  "cache-dir": "text",
  once: "switch",
} as const satisfies Record<string, keyof ValueOf>;

const EVERYWHERE = [
  "json",
  "config",
  "control-plane-url",
  "gateway-url",
  "token",
  "cluster-token",
  "help",
] as const;

const S3 = ["s3-endpoint-url", "s3-region", "s3-access-key-id", "s3-secret-access-key"] as const;
const UPLOAD = ["s3-uri", "file", "skip-seed", ...S3, "cache-dir", "node-agent-bin"] as const;
const MODEL = [
  "id",
  "name",
  "hf-repo",
  ...UPLOAD,
  "engine",
  "format",
  "vram-mb",
  "context-length",
  "cache-reuse-tokens",
  "spec-type",
  "spec-ngram-min",
  "spec-ngram-max",
  "spec-ngram-match",
  "spec-draft-file",
  "spec-draft-s3-uri",
  "spec-draft-min",
  "spec-draft-max",
  "spec-draft-sampling",
  "extra-arg",
] as const;
const JOB = [
  "id",
  "base-model",
  "base-model-id",
  "base-s3-uri",
  "dataset",
  "dataset-s3-uri",
  "output-s3-uri",
  ...S3,
  "cache-dir",
  "node-agent-bin",
  "register-model",
  "name",
  "hf-repo",
  "vram-mb",
  "context-length",
] as const;

/** Every command with its own flags. It has those in `EVERYWHERE` as well. */
export const COMMANDS = {
  help: [],
  login: [
    "email",
    "password",
    "name",
    "sign-up",
    "device",
    "client-id",
    "poll-interval-ms",
    "timeout-sec",
  ],
  "providers list": [],
  "providers add": [
    "id",
    "name",
    "kind",
    "endpoint-url",
    "region",
    "org",
    "api-key",
    "aws-access-key-id",
    "aws-secret-access-key",
    "aws-session-token",
    ...S3,
  ],
  "models list": [],
  "models push": MODEL,
  "models update": [...MODEL, "clear-spec", "clear-extra-args"],
  "models delete": ["id"],
  "adapters list": ["base-model", "base-model-id"],
  "adapters push": ["id", "name", ...UPLOAD, "base-model", "base-model-id", "default-scale"],
  "adapters delete": ["id"],
  "deployments list": [],
  "deployments create": [
    "id",
    "model",
    "model-id",
    "provider",
    "provider-id",
    "fallback-providers",
    "adapters",
    "instance-type",
    "fallback-instance-types",
    "min-replicas",
    "max-replicas",
    "max-concurrent",
    "max-concurrent-per-worker",
    "idle-timeout",
    "idle-timeout-sec",
  ],
  "deployments delete": ["id"],
  "adapt quantize": [...JOB, "target-quant", "quant", "chunks", "allow-requantize"],
  "adapt finetune": [...JOB, "epochs", "learning-rate", "lr"],
  "adapt jobs": ["status", "base-model", "base-model-id", "limit"],
  "adapt gate": ["baseline", "candidate", "max-regression-pct", "job-id", "id"],
  "keys list": [],
  "keys create": ["name", "models", "provider", "provider-id", "org"],
  "keys revoke": ["id", "key-id"],
  "node join": [
    "node-id",
    "vram-mb",
    "peer-addr",
    "rdma-device",
    "cache-dir",
    "node-agent-bin",
    "once",
  ],
  fleet: [],
  usage: ["model", "model-id", "provider", "provider-id", "engine", "key-id", "limit"],
  config: [],
} as const satisfies Record<string, readonly Flag[]>;

/** Here `--id` can be left out, as in `ngpu models delete qwen`. */
const TAKE_AN_ID: ReadonlySet<string> = new Set<Command>([
  "models update",
  "models delete",
  "adapters delete",
  "deployments delete",
  "keys revoke",
]);

type Flag = keyof typeof FLAGS;
type Command = keyof typeof COMMANDS;
type FlagOf<Name extends Command> = (typeof COMMANDS)[Name][number] | (typeof EVERYWHERE)[number];

/** The values of the flags that are given. */
export type Options<Names extends Flag> = { [Name in Names]?: ValueOf[(typeof FLAGS)[Name]] };

/** The flags of an upload that say where the storage is. */
export type StorageOptions = Options<(typeof S3)[number] | "cache-dir">;

/** One of the commands, with the values of its flags and of no others. */
export type CommandLine = {
  [Name in Command]: { command: Name; opts: Options<FlagOf<Name>> };
}[Command];

interface GivenFlag {
  /** As it was written, but without its value */
  flag: string;
  value?: string;
}

/** Reads a command. Fails at the first flag, value or word that the command doesn't have or that doesn't fit. */
export function readCommandLine(argv: readonly string[]): CommandLine {
  const { given, words } = split(argv);
  if (given.some(({ flag }) => flag === "--help" || flag === "-h")) {
    return { command: "help", opts: {} };
  }

  const { command, rest } = findCommand(words);
  const title = words.length > 0 ? `\`ngpu ${command}\`` : "`ngpu`";
  const known: string[] = [...COMMANDS[command], ...EVERYWHERE];
  const opts: Record<string, unknown> = {};
  for (const part of given) {
    const name = part.flag.slice(2);
    if (!part.flag.startsWith("--") || !known.includes(name)) {
      const flags = known.map((flag) => `--${flag}`).join(", ");
      throw new Error(`${title} has no flag ${part.flag}. Its flags: ${flags}`);
    }
    const kind = FLAGS[name as Flag];
    const value = readValue(kind, part);
    opts[name] = kind === "words" ? [...((opts[name] as string[]) ?? []), value] : value;
  }

  const takesAnId = TAKE_AN_ID.has(command);
  if (takesAnId && opts.id === undefined && opts["key-id"] === undefined) opts.id = rest.shift();
  if (rest.length > 0) {
    const reason = takesAnId
      ? "takes one ID"
      : "takes only flags. A value that contains a space needs quotes";
    throw new Error(`Unexpected word '${rest[0]}': ${title} ${reason}`);
  }
  return { command, opts } as CommandLine;
}

/** Takes a command apart: the flags with what belongs to them, and the words in between. */
function split(argv: readonly string[]): { given: GivenFlag[]; words: string[] } {
  const given: GivenFlag[] = [];
  const words: string[] = [];
  const rest = [...argv];
  for (let word = rest.shift(); word !== undefined; word = rest.shift()) {
    if (word === "--") {
      words.push(...rest.splice(0));
      continue;
    }
    if (!word.startsWith("-")) {
      words.push(word);
      continue;
    }
    const kind = kindOf(word);
    const equals = word.indexOf("=");
    if (equals !== -1) {
      given.push({ flag: word.slice(0, equals), value: word.slice(equals + 1) });
    } else if (kind === undefined || kind === "switch") {
      given.push({ flag: word });
    } else {
      // A flag of `ngpu` is not a value, so `--models --name teammate` lacks the models
      const isValue = rest.length > 0 && (kind === "words" || kindOf(rest[0]!) === undefined);
      given.push({ flag: word, value: isValue ? rest.shift() : undefined });
    }
  }
  return { given, words };
}

/** The kind of a flag of `ngpu`, or nothing for any other word. */
function kindOf(word: string): keyof ValueOf | undefined {
  if (word === "-h") return FLAGS.help;
  const name = word.startsWith("--") ? word.slice(2).replace(/=.*/s, "") : "";
  return Object.hasOwn(FLAGS, name) ? FLAGS[name as Flag] : undefined;
}

/** Finds the command that the first words name. A list is what `ngpu models` and the like mean on their own. */
function findCommand(words: string[]): { command: Command; rest: string[] } {
  const isCommand = (name: string): name is Command => Object.hasOwn(COMMANDS, name);
  const [group = "help", action = group === "adapt" ? "jobs" : "list"] = words;
  if (isCommand(group)) return { command: group, rest: words.slice(1) };
  const command = `${group} ${action}`;
  if (isCommand(command)) return { command, rest: words.slice(2) };

  const inGroup = Object.keys(COMMANDS).filter((name) => name.startsWith(`${group} `));
  throw new Error(
    inGroup.length > 0
      ? `Unknown command '${words.slice(0, 2).join(" ")}'. Expected one of: ${inGroup.join(", ")}`
      : `Unknown command '${group}'. Run 'ngpu --help' for usage.`,
  );
}

function readValue(kind: keyof ValueOf, { flag, value }: GivenFlag): unknown {
  if (kind === "switch") {
    if (value !== undefined) throw new Error(`${flag} takes no value`);
    return true;
  }
  const text = kind === "words" ? value : value?.trim();
  if (!text) throw new Error(`${flag} needs a value`);
  if (kind === "text" || kind === "words") return text;
  if (kind === "list") {
    const items = text
      .split(",")
      .map((item) => item.trim())
      .filter((item) => item !== "");
    if (items.length === 0) throw new Error(`${flag} needs a value`);
    return items;
  }
  const number = Number(text);
  if (kind === "whole" && !(/^\d+$/.test(text) && Number.isSafeInteger(number))) {
    throw new Error(`${flag} needs a whole number, not '${text}'`);
  }
  if (!Number.isFinite(number)) throw new Error(`${flag} needs a number, not '${text}'`);
  return number;
}
