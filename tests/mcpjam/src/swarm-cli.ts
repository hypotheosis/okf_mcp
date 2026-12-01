// Entry point of `just mcpjam-swarm`: provisions the okf-mcp side of a live
// MCPJam swarm, checks it, and tears it down (see README, "Live swarm").
//
//   npx tsx src/swarm-cli.ts <goalId> [--sessions N] [--keep] [--dry-run]
//
// Environment (never on the command line, never printed):
//   OKF_MCP_URL  the MCP endpoint, e.g. https://staging.example.com/mcp
//   OKF_MCP_KEY  an admin key reaching every catalog (setup and teardown only)
import { randomBytes } from "node:crypto";

import { CatalogAdmin } from "./admin.js";
import { OkfSession, type Outcome, type Target } from "./okf.js";
import { fixtureSeeds, KeyAdmin, runSwarm, type Hooks, type SessionInfo } from "./swarm.js";

/** Parsed command line. */
export interface Args {
    goalId: string;
    sessions: number;
    keep: boolean;
    dryRun: boolean;
}

/**
 * Parses the command line.
 *
 * @param argv - the arguments after the script name.
 * @returns the arguments.
 * @throws on a missing goal id, an unknown flag or a bad session count.
 */
export function parseArgs(argv: string[]): Args {
    const args: Args = { goalId: "", sessions: 1, keep: false, dryRun: false };
    for (let i = 0; i < argv.length; i++) {
        const arg = argv[i] as string;
        if (arg === "--keep") args.keep = true;
        else if (arg === "--dry-run") args.dryRun = true;
        else if (arg === "--sessions") {
            const value = Number(argv[++i]);
            // Each session is billed on MCPJam's side; 50 is a sanity cap.
            if (!Number.isInteger(value) || value < 1 || value > 50) {
                throw new Error("--sessions must be an integer from 1 to 50");
            }
            args.sessions = value;
        } else if (arg.startsWith("--")) throw new Error(`unknown flag ${arg}`);
        else if (args.goalId === "") args.goalId = arg;
        else throw new Error(`unexpected argument ${arg}`);
    }
    if (args.goalId === "") throw new Error("usage: mcpjam-swarm <goalId> [--sessions N] [--keep] [--dry-run]");
    return args;
}

function required(name: string): string {
    const value = process.env[name];
    if (value === undefined || value === "") throw new Error(`${name} is required`);
    return value;
}

// A Target for OkfSession: only `url` and `key` matter to `open`.
function targetFor(url: string, key: string): Target {
    return { mode: "remote", url, key, isolation: "catalog", catalogs: {}, runFolder: "" };
}

/** The real seeding and verification, over MCP. */
export function realHooks(url: string, adminKey: string, log: (line: string) => void): Hooks {
    return {
        log,
        async seed(catalog) {
            const session = await OkfSession.open(targetFor(url, adminKey), catalog);
            try {
                const changeset = await session.openChangeset();
                for (const seed of fixtureSeeds()) {
                    await session.call("create_concept", {
                        path: seed.target,
                        frontmatter: { type: seed.type, title: seed.title, description: seed.description },
                        body: seed.body,
                        index_summary: seed.description,
                        changeset,
                    });
                }
                await session.publish(changeset, "mcpjam swarm: seed fixtures");
            } finally {
                await session.close();
            }
        },
        // The key reaches its own catalog as its default, and no other.
        async verify(session: SessionInfo, secret: string, others: string[]) {
            const own = await OkfSession.open(targetFor(url, secret), session.catalog);
            try {
                await readOwnSeed(session.index, () =>
                    own.attempt("get_concept", { path: "/infra/ntp.md" }),
                );
                for (const other of others) {
                    const foreign = await own.attempt("get_concept", {
                        path: "/infra/ntp.md",
                        catalog: other,
                    });
                    checkForeignRead(session.index, other, foreign);
                }
            } finally {
                await own.close();
            }
        },
    };
}

/** How long a session key may keep missing its own seed after the publish. */
export const VISIBILITY_WINDOW_MS = 5_000;
/** The pause between two reads of the own seed. */
export const VISIBILITY_STEP_MS = 250;

/** Waiting, injectable so tests need no real time. */
export interface Clock {
    now(): number;
    sleep(ms: number): Promise<void>;
}

const realClock: Clock = {
    now: () => Date.now(),
    sleep: (ms) => new Promise((resolve) => setTimeout(resolve, ms)),
};

/**
 * Reads a session's own seed until it is visible. On a server with several
 * replicas, the key's first read can land on a replica that has not yet seen
 * the seeding publish (README, "Reads after a publish"), so a `NotFound` is
 * retried within `VISIBILITY_WINDOW_MS`. Any other error fails at once.
 *
 * @param index - the session.
 * @param read - one read of `/infra/ntp.md` with the session's key.
 * @param clock - time, for tests.
 * @throws when the seed is still missing after the window, or on any other error.
 */
export async function readOwnSeed(
    index: number,
    read: () => Promise<Outcome>,
    clock: Clock = realClock,
): Promise<void> {
    const until = clock.now() + VISIBILITY_WINDOW_MS;
    for (;;) {
        const outcome = await read();
        if (outcome.ok) return;
        const kind = outcome.error.error;
        if (kind !== "NotFound" || clock.now() >= until) {
            throw new Error(`session ${index}: its key cannot read /infra/ntp.md (${kind})`);
        }
        await clock.sleep(VISIBILITY_STEP_MS);
    }
}

/** The error okf-mcp answers for a catalog outside the key's reach (`src/error.rs`). */
export const OUT_OF_REACH = "CatalogNotSelected";

/**
 * Checks one session key's read of another session's catalog. Only the server's
 * out-of-reach refusal proves isolation; any other error leaves it unproven.
 *
 * @param index - the session whose key made the read.
 * @param other - the other session's catalog.
 * @param outcome - the read's answer.
 * @throws when the read succeeded, or failed for any reason but `OUT_OF_REACH`.
 */
export function checkForeignRead(index: number, other: string, outcome: Outcome): void {
    if (outcome.ok) {
        throw new Error(`session ${index}: its key can read ${other}`);
    }
    if (outcome.error.error !== OUT_OF_REACH) {
        throw new Error(
            `session ${index}: reading ${other} failed with ${outcome.error.error}, ` +
                `not ${OUT_OF_REACH}, so isolation is unproven`,
        );
    }
}

/** Runs the CLI; returns the exit code. */
export async function main(argv: string[], log: (line: string) => void): Promise<number> {
    let args: Args;
    try {
        args = parseArgs(argv);
    } catch (error) {
        log(error instanceof Error ? error.message : String(error));
        return 2;
    }
    const prefix = `mcpjam-${Date.now().toString(36)}-${randomBytes(3).toString("hex")}`;
    const abort = new AbortController();
    const onSignal = (): void => abort.abort();
    // `on`, not `once`: a second Ctrl-C must not kill the process mid-teardown.
    process.on("SIGINT", onSignal);
    process.on("SIGTERM", onSignal);

    // A dry run needs no environment at all: it calls nothing.
    log(`goal ${args.goalId}, ${args.sessions} session(s), run ${prefix}`);
    try {
        const url = args.dryRun ? (process.env.OKF_MCP_URL ?? "") : required("OKF_MCP_URL");
        const adminKey = args.dryRun ? "" : required("OKF_MCP_KEY");
        const apiBase =
            process.env.OKF_MCP_API_URL ?? (url === "" ? "" : `${new URL(url).origin}/api/v1`);
        await runSwarm(
            { prefix, sessions: args.sessions, mcpUrl: url, keep: args.keep, dryRun: args.dryRun, signal: abort.signal },
            new CatalogAdmin(apiBase, adminKey, prefix, { signal: abort.signal }),
            new KeyAdmin(apiBase, adminKey, prefix, { signal: abort.signal }),
            realHooks(url, adminKey, log),
        );
        return 0;
    } catch (error) {
        log(`failed: ${error instanceof Error ? error.message : String(error)}`);
        return abort.signal.aborted ? 130 : 1;
    }
}

if (import.meta.url === `file://${process.argv[1]}`) {
    main(process.argv.slice(2), (line) => console.info(line)).then((code) => process.exit(code));
}
