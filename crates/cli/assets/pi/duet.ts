/**
 * duet for pi: share this pi session with another person or agent.
 *
 * duet-pi-extension (`duet doctor` looks for this marker)
 *
 * pi has no MCP elicitation, so this extension runs `duet mcp` as its own
 * child and is its MCP client:
 *
 * - `/duet share [read-only|ask|auto|bypass] [minutes] [relay|sheprd] [code:off|code:ask] [reviewer] [--record]`,
 *   `/duet status|stop|guests|guest-mode|limits|rules|kick <guest>|lock|unlock|audit|reviews|forward <n>|handoff|withdraw`,
 *   `/duet room [text | mute <guest> | unmute <guest> | close | open]`, and the same
 *   tools for the model (`share` asks you first);
 * - guests read this session's conversation, which the extension sends to
 *   duet as it changes (no reasoning);
 * - every guest request duet asks about shows as a pi dialog with the whole
 *   text, labelled as coming from a guest, refusal first: pi's own confirm
 *   preselects Yes, so an Enter meant for the editor would approve it, and
 *   here it refuses instead; joins, leaves, and
 *   other duet notes show as notifications, and the footer says while the
 *   session is shared;
 * - prompts you approve (or that the mode lets through after you saw them)
 *   are queued into this session as follow-up user messages, framed as a
 *   guest's.
 *
 * Nothing a guest sends reaches the agent unless you saw it here first: a
 * question nobody answers in time is refused. The share ends with the pi
 * session (/new, /resume, /reload, or quitting).
 *
 * Installed by `duet install --harness pi`. To try it without installing:
 * `pi -e <path to this file>`, with `duet` on PATH or `DUET_BIN` set.
 */

import { type ChildProcessWithoutNullStreams, spawn } from "node:child_process";
import { createInterface } from "node:readline";

import type { ExtensionAPI, ExtensionContext } from "@earendil-works/pi-coding-agent";

// `duet install` fills these in.
const INSTALLED_EXE: string | undefined = undefined;
const INSTALLED_RELAY: string | undefined = undefined;

/** Tools of `duet mcp` that only make sense for harnesses without delivery, and `share_cap`: pi sends no usage, so no cap could apply. */
const SKIPPED_TOOLS = new Set(["share_inbox", "share_wait", "share_post", "share_cap"]);

/** duet waits 110 s for an answer; close the dialog before it gives up. */
const ANSWER_MS = 100_000;

/** Entries sent to duet; it keeps 80. */
const MAX_ITEMS = 80;

/** How long conversation updates settle before they are sent. */
const SETTLE_MS = 250;

/** How duet frames a guest's prompt (`framing::block`): an opening tag naming
 * the guest, a note, a blank line, the text, and the closing tag. */
const GUEST_OPEN = '<duet-guest-prompt from="';
const GUEST_CLOSE = "\n</duet-guest-prompt>";

/** The guest and text of a prompt duet framed, or undefined for anyone else's. */
function guestPrompt(text: string): { name: string; text: string } | undefined {
	if (!text.startsWith(GUEST_OPEN) || !text.endsWith(GUEST_CLOSE)) return undefined;
	const nameEnd = text.indexOf('">', GUEST_OPEN.length);
	const bodyStart = text.indexOf("\n\n");
	if (nameEnd < 0 || bodyStart < 0) return undefined;
	return {
		name: text.slice(GUEST_OPEN.length, nameEnd).replace(/^guest /, ""),
		text: text.slice(bodyStart + 2, text.length - GUEST_CLOSE.length),
	};
}

const MODES = ["read-only", "ask", "auto", "bypass"];
const COMMANDS = ["share", "status", "stop", "guests", "guest-mode", "limits", "rules", "invite", "revoke", "kick", "lock", "unlock", "audit", "room", "reviews", "forward", "handoff", "withdraw"];

/** Words of a `/duet` command line; "double" or 'single' quotes keep spaces. */
function words(line: string): string[] {
	const found: string[] = [];
	for (const match of line.matchAll(/"([^"]*)"|'([^']*)'|(\S+)/g)) {
		found.push(match[1] ?? match[2] ?? match[3] ?? "");
	}
	return found;
}

/** `/duet limits [prompts N] [chars N] [per-minute N]`: what `share_limits` takes. */
function limits(rest: string[]): Json | string {
	const keys: Record<string, string> = { prompts: "max_prompts", chars: "max_prompt_chars", "per-minute": "requests_per_minute" };
	const call: Json = {};
	for (let i = 0; i < rest.length; i += 2) {
		const key = keys[rest[i]];
		const value = rest[i + 1];
		if (!key || value === undefined || !/^\d+$/.test(value)) return "usage: /duet limits [prompts N] [chars N] [per-minute N]";
		call[key] = Number(value);
	}
	return call;
}

/** `/duet rules [deny <pattern>]... [allow <pattern>]... [questions-only]`: what `share_rules` takes. */
function rules(rest: string[]): Json | string {
	const call: Json = { deny: [], allow: [], questions_only: false };
	for (let i = 0; i < rest.length; i++) {
		const word = rest[i];
		if (word === "questions-only") call.questions_only = true;
		else if ((word === "deny" || word === "allow") && rest[i + 1] !== undefined) call[word].push(rest[++i]);
		else return 'usage: /duet rules [deny "<pattern>"]... [allow "<pattern>"]... [questions-only]';
	}
	return call;
}

type Json = any;

const REFUSE = "No, refuse";
const ALLOW = "Yes, allow";

/** Yes or no, refusal preselected; no answer is a no. */
async function ask(ctx: ExtensionContext, title: string, message: string, signal?: AbortSignal): Promise<boolean> {
	if (!ctx.hasUI) return false;
	const choice = await ctx.ui.select(`${title}\n${message}`, [REFUSE, ALLOW], { signal });
	return choice === ALLOW;
}

interface ToolResult {
	text: string;
	isError: boolean;
}

/** A JSON-RPC connection to `duet mcp` over its stdio. */
class Duet {
	private child: ChildProcessWithoutNullStreams;
	private nextId = 0;
	private pending = new Map<number, { resolve: (v: Json) => void; reject: (e: Error) => void }>();
	private stderr: string[] = [];
	exited = false;

	constructor(
		exe: string,
		private onRequest: (method: string, params: Json) => Promise<Json>,
		private onNotification: (method: string, params: Json) => void,
		private onExit: () => void,
	) {
		const env = { ...process.env };
		if (INSTALLED_RELAY && !env.DUET_RELAY) env.DUET_RELAY = INSTALLED_RELAY;
		this.child = spawn(exe, ["mcp"], { env, stdio: ["pipe", "pipe", "pipe"] });
		this.child.on("error", (error) => {
			this.stderr.push(String(error));
			this.close();
		});
		this.child.on("exit", () => this.close());
		createInterface({ input: this.child.stderr }).on("line", (line) => {
			this.stderr.push(line);
			if (this.stderr.length > 20) this.stderr.shift();
		});
		createInterface({ input: this.child.stdout }).on("line", (line) => this.receive(line));
	}

	private close() {
		if (this.exited) return;
		this.exited = true;
		const why = new Error(`duet mcp exited${this.stderr.length ? `: ${this.stderr.join("\n")}` : ""}`);
		for (const waiting of this.pending.values()) waiting.reject(why);
		this.pending.clear();
		this.onExit();
	}

	private write(message: Json) {
		if (this.exited) return;
		this.child.stdin.write(`${JSON.stringify({ jsonrpc: "2.0", ...message })}\n`);
	}

	private receive(line: string) {
		let message: Json;
		try {
			message = JSON.parse(line);
		} catch {
			return;
		}
		if (message.method === undefined) {
			const waiting = this.pending.get(message.id);
			if (!waiting) return;
			this.pending.delete(message.id);
			if (message.error) waiting.reject(new Error(message.error.message ?? "duet error"));
			else waiting.resolve(message.result);
			return;
		}
		if (message.id === undefined) {
			this.onNotification(message.method, message.params ?? {});
			return;
		}
		this.onRequest(message.method, message.params ?? {}).then(
			(result) => this.write({ id: message.id, result }),
			(error) => this.write({ id: message.id, error: { code: -32603, message: String(error?.message ?? error) } }),
		);
	}

	request(method: string, params: Json = {}): Promise<Json> {
		if (this.exited) return Promise.reject(new Error("duet mcp is not running"));
		const id = ++this.nextId;
		return new Promise((resolve, reject) => {
			this.pending.set(id, { resolve, reject });
			this.write({ id, method, params });
		});
	}

	notify(method: string, params: Json = {}) {
		this.write({ method, params });
	}

	async call(name: string, args: Json = {}): Promise<ToolResult> {
		const result = await this.request("tools/call", { name, arguments: args });
		const text = (result?.content ?? [])
			.filter((part: Json) => part?.type === "text")
			.map((part: Json) => part.text)
			.join("\n");
		return { text, isError: result?.isError === true };
	}

	stop() {
		if (this.exited) return;
		// Closing stdin ends `duet mcp`, which stops the share.
		this.child.stdin.end();
		setTimeout(() => {
			if (!this.exited) this.child.kill();
		}, 2_000).unref();
	}
}

/** Text of a user message's content. */
function contentText(content: Json): string {
	if (typeof content === "string") return content;
	if (!Array.isArray(content)) return "";
	return content
		.map((part: Json) => (part?.type === "text" ? part.text : part?.type === "image" ? "[image]" : ""))
		.filter(Boolean)
		.join("\n");
}

/** A tool call in one line: the command or path when there is one. */
function toolTitle(name: string, args: Json): string {
	const main = args?.command ?? args?.path ?? args?.file_path ?? args?.pattern;
	const detail = typeof main === "string" ? main : JSON.stringify(args ?? {});
	const line = detail.replace(/\s+/g, " ").trim();
	return `${name}: ${line.length > 200 ? `${line.slice(0, 200)}…` : line}`;
}

/** The current branch as duet's conversation entries, newest last. */
function snapshot(ctx: ExtensionContext): Json[] {
	const items: Json[] = [];
	const results = new Map<string, boolean>();
	const branch = ctx.sessionManager.getBranch() as Json[];
	for (const entry of branch) {
		const message = entry?.type === "message" ? entry.message : undefined;
		if (message?.role === "toolResult") results.set(message.toolCallId, message.isError === true);
	}
	for (const entry of branch) {
		if (entry?.type === "compaction") {
			items.push({ type: "notice", text: "earlier conversation compacted" });
			continue;
		}
		if (entry?.type !== "message") continue;
		const message = entry.message;
		if (message?.role === "user") {
			const text = contentText(message.content);
			const guest = guestPrompt(text);
			if (guest) {
				items.push({ type: "guest", name: `${guest.name} via duet`, text: guest.text });
			} else {
				items.push({ type: "person", text });
			}
		} else if (message?.role === "assistant" && Array.isArray(message.content)) {
			const text = message.content
				.filter((part: Json) => part?.type === "text")
				.map((part: Json) => part.text)
				.join("\n");
			if (text.trim()) items.push({ type: "agent", text });
			for (const part of message.content) {
				if (part?.type !== "toolCall") continue;
				const failed = results.get(part.id);
				const status = failed === undefined ? "running" : failed ? "failed" : "done";
				items.push({ type: "tool", id: part.id, status, title: toolTitle(part.name, part.arguments) });
			}
		}
	}
	return items.slice(-MAX_ITEMS);
}

export default function (pi: ExtensionAPI) {
	let duet: Duet | undefined;
	let ui: ExtensionContext | undefined;
	let shared = false;
	let mode = "read-only";
	let working = false;
	let settle: ReturnType<typeof setTimeout> | undefined;
	let latest: ExtensionContext | undefined;
	let registered = false;
	/** Questions are shown one at a time, in the order duet asks. */
	let questions: Promise<unknown> = Promise.resolve();

	const exe = process.env.DUET_BIN ?? INSTALLED_EXE ?? "duet";

	function setStatus() {
		ui?.ui.setStatus("duet", shared ? `duet: shared (${mode})` : undefined);
	}

	function sendConversation(ctx: ExtensionContext | undefined) {
		if (!duet || !ctx) return;
		duet.notify("notifications/duet/conversation", {
			items: snapshot(ctx),
			status: working ? "working" : "idle",
		});
	}

	function changed(ctx: ExtensionContext) {
		latest = ctx;
		if (!shared || settle) return;
		settle = setTimeout(() => {
			settle = undefined;
			sendConversation(latest);
		}, SETTLE_MS);
	}

	/** Ask the person about a guest request; only a yes lets it through. */
	function elicit(params: Json): Promise<Json> {
		const deadline = Date.now() + ANSWER_MS;
		const asked = questions.then(async () => {
			const left = deadline - Date.now();
			if (!ui?.hasUI || left <= 0) throw new Error("nobody answered");
			const signal = AbortSignal.timeout(left);
			const allowed = await ask(ui, "duet asks", String(params?.message ?? ""), signal);
			if (signal.aborted) throw new Error("nobody answered in time");
			return allowed ? { action: "accept", content: { allow: true } } : { action: "decline" };
		});
		questions = asked.catch(() => undefined);
		return asked;
	}

	/** Queue an approved guest prompt into this session. */
	async function deliver(params: Json): Promise<Json> {
		const text = params?.text;
		if (typeof text !== "string" || !text.trim()) throw new Error("no prompt");
		if (ui?.isIdle()) pi.sendUserMessage(text);
		else pi.sendUserMessage(text, { deliverAs: "followUp" });
		return { delivered: true };
	}

	async function onRequest(method: string, params: Json): Promise<Json> {
		switch (method) {
			case "elicitation/create":
				return elicit(params);
			case "duet/prompt":
				return deliver(params);
			case "ping":
				return {};
			default:
				throw new Error(`unknown method ${method}`);
		}
	}

	function onNotification(method: string, params: Json) {
		if (method === "notifications/message" && typeof params?.data === "string") {
			ui?.ui.notify(`duet: ${params.data}`, "info");
		}
	}

	async function start(ctx: ExtensionContext): Promise<Duet> {
		if (duet && !duet.exited) return duet;
		const connection = new Duet(exe, onRequest, onNotification, () => {
			if (duet === connection) {
				duet = undefined;
				if (shared) ui?.ui.notify("duet: sharing ended (duet mcp exited)", "warning");
				shared = false;
				setStatus();
			}
		});
		duet = connection;
		await connection.request("initialize", {
			protocolVersion: "2025-06-18",
			clientInfo: { name: "pi", version: "duet-extension" },
			capabilities: {
				...(ctx.hasUI ? { elicitation: { form: {} } } : {}),
				experimental: { "duet/source": {} },
			},
		});
		connection.notify("notifications/initialized");
		if (!registered) {
			registered = true;
			await registerTools(connection);
		}
		return connection;
	}

	async function registerTools(connection: Duet) {
		const listed = await connection.request("tools/list");
		for (const tool of listed?.tools ?? []) {
			if (SKIPPED_TOOLS.has(tool.name)) continue;
			pi.registerTool({
				name: tool.name,
				label: `duet ${tool.name.replace(/^share_?/, "") || "share"}`,
				description: `${tool.description} (duet)`,
				parameters: tool.inputSchema,
				async execute(_id: string, params: Json, _signal: unknown, _update: unknown, ctx: ExtensionContext) {
					const result = await run(ctx, tool.name, params ?? {}, true);
					if (result.isError) throw new Error(result.text);
					return { content: [{ type: "text", text: result.text }], details: {} };
				},
			} as Json);
		}
	}

	/** Call a duet tool, for the model (`fromModel`) or for `/duet`. */
	async function run(ctx: ExtensionContext, name: string, args: Json, fromModel: boolean): Promise<ToolResult> {
		ui = ctx;
		// Always ask: `shared` is only this extension's view, and a share can
		// end without it knowing (the link expired, the relay closed it).
		if (name === "share" && fromModel) {
			const what = `${args.mode ?? "read-only"}, ${args.ttl_minutes ?? 30} minutes${args.via ? `, via ${args.via}` : ""}, code ${args.code ?? "ask"}${args.reviewer ? ", with a reviewer link" : ""}${args.record ? ", recorded on this machine" : ""}`;
			const allowed = await ask(
				ctx,
				"duet: share this session?",
				`The agent wants to share this pi session with duet (${what}). Guests will read the conversation${args.code === "off" ? "" : ", and may read this repository's code"}.`,
			);
			if (!allowed) return { text: "The user did not allow sharing this session.", isError: true };
		}
		const connection = await start(ctx);
		if (name === "share") sendConversation(ctx);
		const result = await connection.call(name, args);
		if (name === "share" && !result.isError && !shared) {
			shared = true;
			mode = args.mode ?? "read-only";
		}
		if (name === "share_stop") shared = false;
		setStatus();
		return result;
	}

	/** `/duet <command>` as tool calls. */
	function parse(args: string): { name: string; args: Json } | string {
		const [command = "", ...rest] = words(args.trim());
		switch (command) {
			case "share": {
				const share: Json = {};
				for (const word of rest) {
					if (MODES.includes(word)) share.mode = word;
					else if (/^\d+$/.test(word)) share.ttl_minutes = Number(word);
					else if (word === "relay" || word === "sheprd") share.via = word;
					else if (/^code:(off|ask)$/.test(word)) share.code = word.slice(5);
					else if (word === "--record" || word === "record") share.record = true;
					else if (word === "reviewer") share.reviewer = true;
					else return `unknown share option \`${word}\``;
				}
				return { name: "share", args: share };
			}
			case "status":
			case "stop":
			case "guests":
			case "audit":
			case "reviews":
				return { name: `share_${command}`, args: {} };
			case "guest-mode": {
				// `[guest] <mode> [minutes]`; no guest sets the share's mode.
				const call: Json = {};
				const guest: string[] = [];
				for (const word of rest) {
					if (MODES.includes(word) || word === "default") call.mode = word;
					else if (/^\d+$/.test(word)) call.minutes = Number(word);
					else guest.push(word);
				}
				if (!call.mode) return "say which mode: /duet guest-mode [guest] <read-only|ask|auto|bypass|default> [minutes]";
				if (guest.length) call.guest = guest.join(" ");
				return { name: "share_guest_mode", args: call };
			}
			case "limits":
			case "rules": {
				const call = command === "limits" ? limits(rest) : rules(rest);
				return typeof call === "string" ? call : { name: `share_${command}`, args: call };
			}
			case "forward":
				return /^\d+$/.test(rest[0] ?? "")
					? { name: "share_forward_review", args: { id: Number(rest[0]) } }
					: "say which note: /duet forward <number from /duet reviews>";
			case "invite":
				return rest.length ? { name: "share_invite", args: { name: rest.join(" ") } } : "say which invite: /duet invite <name>";
			case "revoke":
				return rest.length ? { name: "share_revoke", args: { invite: rest.join(" ") } } : "say which invite: /duet revoke <invite>";
			case "kick":
				return rest.length ? { name: "share_kick", args: { guest: rest.join(" ") } } : "say which guest: /duet kick <name or id>";
			case "lock":
				return { name: "share_lock", args: { locked: true } };
			case "unlock":
				return { name: "share_lock", args: { locked: false } };
			case "withdraw":
				return { name: "share_handoff_withdraw", args: {} };
			case "handoff": {
				const [guest, ...note] = rest;
				const handoff: Json = {};
				if (guest) handoff.guest = guest;
				if (note.length) handoff.note = note.join(" ");
				return { name: "share_handoff", args: handoff };
			}
			case "room": {
				// The text keeps its own spacing: everything after `room`.
				const text = args.trim().slice(command.length).trim();
				const [sub = "", ...who] = rest;
				if (sub === "mute" || sub === "unmute") {
					return who.length
						? { name: "share_room_mute", args: { guest: who.join(" "), muted: sub === "mute" } }
						: `say which guest: /duet room ${sub} <name or id>`;
				}
				if (rest.length === 1 && (sub === "close" || sub === "open")) {
					return { name: "share_room_close", args: { closed: sub === "close" } };
				}
				return text ? { name: "share_room_post", args: { text } } : { name: "share_room_read", args: {} };
			}
			default:
				return "";
		}
	}

	const USAGE =
		"/duet share [read-only|ask|auto|bypass] [minutes] [relay|sheprd] [code:off|code:ask] [reviewer] [--record] | status | stop | guests | guest-mode [guest] <mode> [minutes] | limits [prompts N] [chars N] [per-minute N] | rules [deny \"<pattern>\"] [allow \"<pattern>\"] [questions-only] | invite <name> | revoke <invite> | kick <guest> | lock | unlock | audit | room [text | mute <guest> | unmute <guest> | close | open] (a text of just `close` or `open` is the command) | reviews | forward <n> | handoff [guest] [note] | withdraw";

	pi.registerCommand("duet", {
		description: "Share this session with duet: share, status, stop, guests, guest-mode, limits, rules, invite, revoke, kick, lock, audit, room, reviews, handoff, withdraw",
		getArgumentCompletions: (prefix: string) => {
			const items = COMMANDS.filter((c) => c.startsWith(prefix)).map((c) => ({ value: c, label: c }));
			return items.length ? items : null;
		},
		handler: async (args: string, ctx: ExtensionContext) => {
			const parsed = parse(args);
			if (typeof parsed === "string") {
				ctx.ui.notify(parsed ? `duet: ${parsed}\n${USAGE}` : USAGE, parsed ? "warning" : "info");
				return;
			}
			try {
				const result = await run(ctx, parsed.name, parsed.args, false);
				ctx.ui.notify(result.text, result.isError ? "error" : "info");
			} catch (error) {
				ctx.ui.notify(`duet: ${(error as Error).message}`, "error");
			}
		},
	});

	pi.on("session_start", async (_event, ctx) => {
		ui = ctx;
		latest = ctx;
		try {
			await start(ctx);
		} catch {
			// `duet` is missing or broken: /duet reports it when used.
		}
	});

	pi.on("message_end", async (_event, ctx) => changed(ctx));
	pi.on("tool_execution_end", async (_event, ctx) => changed(ctx));
	pi.on("session_tree", async (_event, ctx) => changed(ctx));
	pi.on("session_compact", async (_event, ctx) => changed(ctx));
	pi.on("agent_start", async (_event, ctx) => {
		working = true;
		changed(ctx);
	});
	pi.on("agent_settled", async (_event, ctx) => {
		working = false;
		changed(ctx);
	});

	pi.on("session_shutdown", async () => {
		if (settle) clearTimeout(settle);
		settle = undefined;
		shared = false;
		setStatus();
		duet?.stop();
		duet = undefined;
		ui = undefined;
	});
}
