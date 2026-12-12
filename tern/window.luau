--!strict
-- Clio Tern window half: palette commands, the release and track pickers, the `tern-clio:`
-- link route the host's widget card uses to open panes, and Carly tools.
--
-- A command that runs `clio` here runs it on the machine showing the window, while the
-- widget shows the Clio of the host serving the session. They are the same only in a local
-- session, so those commands hide on iOS and in a window showing a remote session. Opening
-- the player or the review queue goes through layout, which runs the pane on the session's
-- host, so those work everywhere.

type ReleaseRow = {
	id: number,
	title: string,
	album_artist: string,
	year: number?,
	idiom: string,
	track_count: number,
	total_length_ms: number,
}

type TrackRow = {
	id: number,
	release_id: number,
	title: string,
	artist: string,
	album: string,
	year: number?,
	length_ms: number,
	format: string,
}

-- How a picked release or track joins the queue: replace it and start, go after the current
-- track, or go on the end.
type Mode = "now" | "next" | "append"

-- One finished `clio`: `out` is its trimmed stdout when `ok`, `err` the reason when not.
type Run = { ok: boolean, out: string, err: string }

-- A TSP surface `clio` draws in a pane of its own, and the name its tab carries.
type Surface = { command: string, tabName: string }

local PLAYER: Surface = { command = "clio player", tabName = "Clio player" }
local REVIEW: Surface = { command = "clio review", tabName = "Clio review" }
local LAST_QUERY_KEY = "last_query"
local QUICK_MS = 8000
local LIST_MS = 30000
local TRACK_PICK_CAP = 1000
local SEARCH_CAP = 50
local UPCOMING_TRACKS = 10
local VOLUME_STEP_PCT = 5

local function trim(text: string): string
	local trimmed = string.gsub(text, "^%s+", "")
	trimmed = string.gsub(trimmed, "%s+$", "")
	return trimmed
end

local function formatDuration(ms: number): string
	local total = math.floor(math.max(ms, 0) / 1000)
	local hours = math.floor(total / 3600)
	local mins = math.floor((total % 3600) / 60)
	local secs = total % 60
	if hours > 0 then
		return string.format("%d:%02d:%02d", hours, mins, secs)
	end
	return string.format("%d:%02d", mins, secs)
end

local function plural(count: number, noun: string): string
	return if count == 1 then `{count} {noun}` else `{count} {noun}s`
end

-- The last line a failed `clio` printed, without its `clio: ` prefix.
local function failureText(res: ProcessResult): string
	if res.timed_out then
		return "clio timed out"
	end
	local last = ""
	for line in string.gmatch(res.stderr, "[^\r\n]+") do
		last = line
	end
	last = string.gsub(last, "^clio: ", "")
	last = trim(last)
	if last == "" then
		return `clio exited with status {res.status}`
	end
	return last
end

-- What a raised error says, without the `runtime error: ` Tern puts in front of it.
local function errorText(err: any): string
	return (string.gsub(tostring(err), "^runtime error: ", ""))
end

-- Runs `clio`. `done` always runs from a callback with a fresh window `cx`, including when
-- `clio` cannot start, so callers never see an answer before their own call returns.
local function clio(args: { string }, timeoutMs: number, done: (run: Run, cx: WindowCx) -> ())
	local argv = { "clio" }
	for _, arg in args do
		table.insert(argv, arg)
	end
	local opts: ProcessOptions = { timeout_ms = timeoutMs }
	local function finished(res: ProcessResult, cx: WindowCx?)
		if cx ~= nil then
			local run: Run = if res.status == 0
				then { ok = true, out = trim(res.stdout), err = "" }
				else { ok = false, out = "", err = failureText(res) }
			done(run, cx)
		end
	end
	local startError: string? = nil
	xpcall(function()
		tern.process.run(argv, opts, finished)
	end, function(err: any)
		startError = errorText(err)
	end)
	if startError ~= nil then
		local failed: Run = { ok = false, out = "", err = `could not start clio: {startError}` }
		tern.timer(0, function(cx: WindowCx?)
			if cx ~= nil then
				done(failed, cx)
			end
		end)
	end
end

-- Why `clio` commands cannot run from this window, or nil when they can: the widget shows
-- the Clio of the host serving the session, which is this machine only for a local session.
local function unavailableReason(cx: WindowCx): string?
	if tern.runtime.os == "ios" then
		return "Local processes are not supported on iOS."
	end
	if cx.hosts:current().kind ~= "local" then
		return "This window shows a remote session, and these commands control Clio on this machine."
	end
	return nil
end

local function clioAvailable(cx: WindowCx): boolean
	return unavailableReason(cx) == nil
end

-- A palette command that runs `clio` here; it hides where that is the wrong Clio, and says
-- why when something else (a bound chord, Carly) runs it anyway.
local function localCommand(id: string, title: string, icon: string, run: (cx: WindowCx) -> ())
	tern.command({
		id = id,
		title = title,
		icon = icon,
		available = clioAvailable,
		run = function(cx: WindowCx)
			local why = unavailableReason(cx)
			if why ~= nil then
				cx:toast("error", title, why)
				return
			end
			run(cx)
		end,
	})
end

local function transport(id: string, title: string, icon: string, args: { string })
	localCommand(id, title, icon, function(_cx)
		clio(args, QUICK_MS, function(run, fresh)
			if not run.ok then
				fresh:toast("error", title, run.err)
			end
		end)
	end)
end

-- Decodes what `clio --json` printed; nil when it is not a table.
local function decodeJson(text: string): any?
	local ok, decoded = pcall(tern.json.decode, text)
	return if ok and type(decoded) == "table" then decoded else nil
end

-- The snapshot in `clio --json` output: the snapshot itself, or the `{snapshot, queue}`
-- payload `clio queue` prints.
local function snapshotOf(out: string): any?
	local decoded = decodeJson(out)
	if decoded == nil then
		return nil
	end
	return if type(decoded.snapshot) == "table" then decoded.snapshot else decoded
end

local function nextRepeat(mode: any): string
	return if mode == "off" then "all" elseif mode == "all" then "one" else "off"
end

-- The next multiple of the step above or below the volume, so presses land on round numbers.
local function steppedVolumePct(volume: number, direction: number): number
	local pct = math.floor(volume * 100 + 0.5)
	if direction > 0 then
		return math.min(100, math.floor(pct / VOLUME_STEP_PCT) * VOLUME_STEP_PCT + VOLUME_STEP_PCT)
	end
	return math.max(0, math.ceil(pct / VOLUME_STEP_PCT) * VOLUME_STEP_PCT - VOLUME_STEP_PCT)
end

-- Reads the snapshot with `clio <read>`, then runs `clio <next(snapshot)>`; `done` gets the
-- second run's failure or success. Repeat and volume steps both start from what is playing.
local function readThen(
	read: { string },
	nextArgs: (snap: any) -> { string }?,
	done: (run: Run, cx: WindowCx) -> ()
)
	clio(read, QUICK_MS, function(run, cx)
		if not run.ok then
			done(run, cx)
			return
		end
		local snap = snapshotOf(run.out)
		local args = if snap ~= nil then nextArgs(snap) else nil
		if args == nil then
			done({ ok = false, out = "", err = "unreadable answer from clio" }, cx)
			return
		end
		clio(args, QUICK_MS, done)
	end)
end

local function cycleRepeatArgs(snap: any): { string }?
	return { "queue", "--repeat", nextRepeat(snap["repeat"]), "--json" }
end

local function steppedVolumeArgs(direction: number): (snap: any) -> { string }?
	return function(snap: any): { string }?
		if type(snap.volume) ~= "number" then
			return nil
		end
		return { "volume", tostring(steppedVolumePct(snap.volume, direction)), "--json" }
	end
end

transport("play-pause", "Play / pause", "play", { "pause" })
transport("next", "Next track", "frame-next", { "next" })
transport("prev", "Previous track", "frame-prev", { "prev" })
transport("stop", "Stop playback", "stop", { "stop" })
transport("shuffle", "Shuffle queue", "swap", { "queue", "--shuffle" })

localCommand("repeat", "Cycle repeat", "repeat", function(_cx)
	readThen({ "status", "--json" }, cycleRepeatArgs, function(run, fresh)
		if not run.ok then
			fresh:toast("error", "Cycle repeat", run.err)
			return
		end
		local snap = snapshotOf(run.out)
		fresh:toast("info", `Repeat {if snap ~= nil then tostring(snap["repeat"]) else "changed"}`)
	end)
end)

local function volumeCommand(id: string, title: string, icon: string, direction: number)
	localCommand(id, title, icon, function(_cx)
		readThen({ "volume", "--json" }, steppedVolumeArgs(direction), function(run, fresh)
			if not run.ok then
				fresh:toast("error", title, run.err)
				return
			end
			local snap = snapshotOf(run.out)
			local volume = if snap ~= nil and type(snap.volume) == "number" then snap.volume else nil
			fresh:toast("info", if volume ~= nil then `Volume {math.floor(volume * 100 + 0.5)}%` else "Volume changed")
		end)
	end)
end

volumeCommand("volume-up", "Volume up", "plus", 1)
volumeCommand("volume-down", "Volume down", "minus", -1)

-- The last query the user typed to Pick track… or Play query…, shared by both.
local function lastQuery(): string
	local ok, value = pcall(tern.kv.get, LAST_QUERY_KEY)
	return if ok and type(value) == "string" then value else ""
end

local function rememberQuery(query: string)
	if query ~= "" then
		pcall(tern.kv.set, LAST_QUERY_KEY, query)
	end
end

-- Asks for a query, the last one filled in; `done` gets it trimmed, after it is remembered.
local function askQuery(
	cx: WindowCx,
	placeholder: string,
	icon: string,
	action: string,
	done: (query: string, cx: WindowCx) -> ()
)
	local opts: PromptOptions = { value = lastQuery(), placeholder = placeholder, icon = icon, action = action }
	cx:prompt(opts):next(function(text: string?, _err: string?, fresh: WindowCx?)
		if text == nil or fresh == nil then
			return
		end
		local query = trim(text)
		rememberQuery(query)
		done(query, fresh)
	end)
end

-- The effect of a play, for the toast: "Playing Tyranny · 12 tracks".
local function playedText(mode: Mode, name: string, tracks: number?): string
	local what = if tracks ~= nil and tracks > 1 then `{name} · {tracks} tracks` else name
	return if mode == "now"
		then `Playing {what}`
		elseif mode == "next" then `Playing next: {what}`
		else `Added to queue: {what}`
end

-- Offers Play now (the first, so the default), Play next and Append for `subject`.
local function chooseMode(cx: WindowCx, subject: string, chosen: (mode: Mode, cx: WindowCx) -> ())
	local items: { PickItem } = {
		{ label = "Play now", detail = "Replace the queue and start", mode = "now" },
		{ label = "Play next", detail = "After the current track", mode = "next" },
		{ label = "Append", detail = "On the end of the queue", mode = "append" },
	}
	local opts: PickOptions = { items = items, placeholder = `Play {subject}`, icon = "play", action = "play" }
	cx:pick(opts):next(function(item: PickItem?, _err: string?, fresh: WindowCx?)
		if item ~= nil and fresh ~= nil then
			chosen(item.mode :: Mode, fresh)
		end
	end)
end

-- `clio play` for a picked release or track, then a toast of what it did.
local function playPicked(flag: "--release" | "--track", id: number, name: string, tracks: number?, mode: Mode)
	local args = { "play", flag, tostring(id) }
	if mode == "next" then
		table.insert(args, "--next")
	elseif mode == "append" then
		table.insert(args, "--append")
	end
	clio(args, QUICK_MS, function(run, fresh)
		if run.ok then
			fresh:toast("success", playedText(mode, name, tracks))
		else
			fresh:toast("error", `Could not play {name}`, run.err)
		end
	end)
end

local function decodeRows(out: string): { any }?
	local decoded = decodeJson(out)
	return decoded :: { any }?
end

localCommand("pick-play", "Pick release…", "reel", function(_cx)
	-- Every release: the picker filters as you type, so it needs the whole library.
	clio({ "ls", "--albums", "--json" }, LIST_MS, function(run, fresh)
		if not run.ok then
			fresh:toast("error", "Pick release", run.err)
			return
		end
		local releases = decodeRows(run.out) :: { ReleaseRow }?
		if releases == nil then
			fresh:toast("error", "Pick release", "clio did not print a release list.")
			return
		end
		if #releases == 0 then
			fresh:toast("info", "The library is empty", "Run `clio scan` or `clio import` first.")
			return
		end
		local items: { PickItem } = table.create(#releases)
		for i, rel in releases do
			local label = `{rel.album_artist} — {rel.title}`
			if rel.year then
				label ..= ` ({rel.year})`
			end
			items[i] = {
				label = label,
				detail = `{rel.idiom} · {plural(rel.track_count, "track")} · {formatDuration(rel.total_length_ms)}`,
				release = rel,
			}
		end
		local opts: PickOptions = {
			items = items,
			placeholder = `Search {plural(#releases, "release")}`,
			icon = "reel",
			action = "choose",
		}
		fresh:pick(opts):next(function(item: PickItem?, _err: string?, picked: WindowCx?)
			if item == nil or picked == nil then
				return
			end
			local rel = item.release :: ReleaseRow
			local subject = `{rel.title} · {plural(rel.track_count, "track")}`
			chooseMode(picked, subject, function(mode)
				playPicked("--release", rel.id, rel.title, rel.track_count, mode)
			end)
		end)
	end)
end)

localCommand("pick-track", "Pick track…", "wave", function(cx)
	askQuery(cx, "Find tracks, e.g. composer:bach year:1990s", "wave", "search", function(query)
		local args = { "ls", "--limit", tostring(TRACK_PICK_CAP), "--json" }
		if query ~= "" then
			table.insert(args, "--")
			table.insert(args, query)
		end
		clio(args, LIST_MS, function(run, fresh)
			if not run.ok then
				fresh:toast("error", "Pick track", run.err)
				return
			end
			local tracks = decodeRows(run.out) :: { TrackRow }?
			if tracks == nil then
				fresh:toast("error", "Pick track", "clio did not print a track list.")
				return
			end
			if #tracks == 0 then
				fresh:toast("info", "No tracks found", if query ~= "" then query else "Run `clio scan` or `clio import` first.")
				return
			end
			local items: { PickItem } = table.create(#tracks)
			for i, tr in tracks do
				items[i] = {
					label = `{tr.artist} — {tr.title} · {tr.album}`,
					detail = `{formatDuration(tr.length_ms)} · {string.upper(tr.format)}`,
					track = tr,
				}
			end
			local placeholder = if #tracks >= TRACK_PICK_CAP
				then `First {TRACK_PICK_CAP} matches; narrow the query for the rest`
				else `Search {plural(#tracks, "track")}`
			local opts: PickOptions = { items = items, placeholder = placeholder, icon = "wave", action = "choose" }
			fresh:pick(opts):next(function(item: PickItem?, _err: string?, picked: WindowCx?)
				if item == nil or picked == nil then
					return
				end
				local tr = item.track :: TrackRow
				chooseMode(picked, tr.title, function(mode)
					playPicked("--track", tr.id, tr.title, 1, mode)
				end)
			end)
		end)
	end)
end)

localCommand("play-query", "Play query…", "search", function(cx)
	askQuery(cx, "composer:bach year:1990s idiom:score", "search", "play", function(query)
		if query == "" then
			return
		end
		clio({ "play", "--json", "--", query }, QUICK_MS, function(run, fresh)
			if not run.ok then
				fresh:toast("error", `Could not play “{query}”`, run.err)
				return
			end
			local snap = snapshotOf(run.out)
			local queued = if snap ~= nil and type(snap.queue_len) == "number" then snap.queue_len else nil
			fresh:toast("success", playedText("now", `“{query}”`, queued))
		end)
	end)
end)

-- True when a shell reported `command` (alone or with arguments, so `clio player jazz` counts)
-- as the command line the pane runs.
local function typedIn(pane: PaneInfo, command: string): boolean
	local running = pane.running
	if running == nil then
		return false
	end
	local line = trim(running.line)
	return line == command or string.sub(line, 1, #command + 1) == command .. " "
end

-- Focuses the pane already showing `surface`, else opens it in a tab of its own. Panes
-- started with a launch command report no command line, so the tab this plugin opens
-- carries a name (it persists across reloads) that finds it again; a surface the user typed
-- into a shell is found by the command line the shell reported.
local function openSurface(cx: WindowCx, surface: Surface)
	for _, tab in cx.session:tabs() do
		if tab.name == surface.tabName then
			cx.layout:focus(tab.pane)
			return
		end
	end
	for _, pane in cx.session:panes() do
		if typedIn(pane, surface.command) then
			if pane.parked == true then
				cx.layout:unpark(pane.pane)
			else
				cx.layout:focus(pane.pane)
			end
			return
		end
	end
	local pane = cx.layout:new_tab({ command = surface.command })
	if pane == nil then
		cx:toast("error", `Could not open {surface.command}`, "Tern could not start a tab for it.")
		return
	end
	local tab = cx.session:tab_of(pane)
	if tab ~= nil then
		cx.layout:name_tab(tab, surface.tabName)
	end
end

tern.command({
	id = "open-player",
	title = "Open Clio player",
	icon = "open",
	run = function(cx: WindowCx)
		openSurface(cx, PLAYER)
	end,
})

tern.command({
	id = "review-inbox",
	title = "Open Clio review queue",
	icon = "inbox",
	run = function(cx: WindowCx)
		openSurface(cx, REVIEW)
	end,
})

-- The host's widget card cannot lay out panes, so its buttons ask for these links.
tern.route.link(function(link: LinkRequest, cx: WindowCx): RouteDecision?
	local target = string.match(link.url, "^tern%-clio:(%l+)$")
	if target == "player" then
		openSurface(cx, PLAYER)
	elseif target == "review" then
		openSurface(cx, REVIEW)
	else
		return nil
	end
	return { handled = true }
end)

-- Carly tools. `tern.carly` exists on desktop windows only; the phone gets the commands.
local function trackBrief(entry: any): { [string]: any }
	return {
		title = entry.title,
		artist = entry.artist,
		album = entry.album,
		length_s = math.floor(entry.length_ms / 1000),
	}
end

-- A snapshot as Carly reads it. The position is to the second: the wall clock here is.
local function snapshotBrief(snap: any): { [string]: any }
	local position = snap.position_ms
	if snap.state == "playing" then
		position += math.max(0, os.time() * 1000 - snap.anchor_unix_ms)
	end
	local current = snap.current
	if current ~= nil and current.length_ms > 0 then
		position = math.min(position, current.length_ms)
	end
	return {
		state = snap.state,
		track = if current ~= nil then trackBrief(current) else nil,
		position_s = math.floor(position / 1000),
		volume_pct = math.floor(snap.volume * 100 + 0.5),
		repeat_mode = snap["repeat"],
		queue_position = if snap.cursor ~= nil then snap.cursor + 1 else 0,
		queue_len = snap.queue_len,
	}
end

local TRACK_FIELDS = "title: string, artist: string, album: string, length_s: number"
local BRIEF_FIELDS = 'state: "playing" | "paused" | "stopped", track: {'
	.. TRACK_FIELDS
	.. '}?, position_s: number, volume_pct: number, repeat_mode: "off" | "all" | "one", queue_position: number, queue_len: number'
local BRIEF_SIG = "{" .. BRIEF_FIELDS .. "}"

if tern.carly then
	-- Answers `call` from a run of `clio ... --json` that prints a snapshot.
	local function replyWithState(call: ExportCall, run: Run)
		local snap = if run.ok then snapshotOf(run.out) else nil
		if not run.ok then
			call:fail(run.err)
		elseif snap == nil then
			call:fail("unreadable answer from clio")
		else
			call:reply(snapshotBrief(snap))
		end
	end

	-- Fails `call` when `clio` here is not the user's Clio; true when the export may go on.
	local function clioHere(cx: WindowCx, call: ExportCall): boolean
		local why = unavailableReason(cx)
		if why ~= nil then
			call:fail(why)
		end
		return why == nil
	end

	tern.carly.export("search", {
		sig = '(query: string, kind: "releases" | "tracks") -> {{id: number, title: string, artist: string, year: number?, idiom: string, tracks: number, length: string}} | {{id: number, release_id: number, title: string, artist: string, album: string, year: number?, length: string, format: string}}',
		doc = "Search the local Clio music library with Clio's query syntax: bare words match any field, field:value filters (composer:bach year:1990s idiom:score), a leading - negates, an empty query lists the library. kind \"releases\" returns albums, \"tracks\" returns songs. At most "
			.. SEARCH_CAP
			.. " rows, in library order.",
	}, function(query: any, kind: any, cx: WindowCx, call: ExportCall)
		if not clioHere(cx, call) then
			return
		end
		if type(query) ~= "string" or (kind ~= "releases" and kind ~= "tracks") then
			call:fail('Pass a query string and kind "releases" or "tracks".')
			return
		end
		local args = { "ls", "--limit", tostring(SEARCH_CAP), "--json" }
		if kind == "releases" then
			table.insert(args, "--albums")
		end
		local text = trim(query)
		if text ~= "" then
			table.insert(args, "--")
			table.insert(args, text)
		end
		clio(args, LIST_MS, function(run)
			local rows = if run.ok then decodeRows(run.out) else nil
			if not run.ok then
				call:fail(run.err)
				return
			elseif rows == nil then
				call:fail("unreadable answer from clio")
				return
			end
			local brief = {}
			for _, row in rows do
				if kind == "releases" then
					table.insert(brief, {
						id = row.id,
						title = row.title,
						artist = row.album_artist,
						year = row.year,
						idiom = row.idiom,
						tracks = row.track_count,
						length = formatDuration(row.total_length_ms),
					})
				else
					table.insert(brief, {
						id = row.id,
						release_id = row.release_id,
						title = row.title,
						artist = row.artist,
						album = row.album,
						year = row.year,
						length = formatDuration(row.length_ms),
						format = row.format,
					})
				end
			end
			call:reply(brief)
		end)
		return call:wait(LIST_MS + 2000)
	end)

	tern.carly.export("now_playing", {
		sig = "() -> {" .. BRIEF_FIELDS .. ", next: {{" .. TRACK_FIELDS .. "}}}",
		doc = "What Clio is playing: state, current track, position (to the second), volume, repeat mode, queue position and length, and the next "
			.. UPCOMING_TRACKS
			.. " queued tracks.",
	}, function(cx: WindowCx, call: ExportCall)
		if not clioHere(cx, call) then
			return
		end
		clio({ "queue", "--json" }, QUICK_MS, function(run)
			local payload = if run.ok then decodeJson(run.out) else nil
			if not run.ok then
				call:fail(run.err)
			elseif payload == nil or type(payload.snapshot) ~= "table" then
				call:fail("unreadable answer from clio")
			else
				local brief = snapshotBrief(payload.snapshot)
				local upcoming = {}
				local queue = if type(payload.queue) == "table" then payload.queue else {}
				local first = if payload.snapshot.cursor ~= nil then payload.snapshot.cursor + 2 else 1
				for i = first, math.min(#queue, first + UPCOMING_TRACKS - 1) do
					table.insert(upcoming, trackBrief(queue[i]))
				end
				brief.next = upcoming
				call:reply(brief)
			end
		end)
		return call:wait(QUICK_MS + 2000)
	end)

	tern.carly.export("play", {
		sig = '(query: string, mode: "now" | "next" | "append" | "shuffle") -> ' .. BRIEF_SIG,
		doc = "Queue the library tracks matching a Clio query. now replaces the queue and starts it; shuffle does the same in shuffled order (classical works stay in order); next inserts after the current track; append adds to the end. Fails when nothing matches. Use search() to find titles and artists for the query.",
	}, function(query: any, mode: any, cx: WindowCx, call: ExportCall)
		if not clioHere(cx, call) then
			return
		end
		local text = if type(query) == "string" then trim(query) else ""
		if text == "" or (mode ~= "now" and mode ~= "next" and mode ~= "append" and mode ~= "shuffle") then
			call:fail('Pass a nonempty query and mode "now", "next", "append" or "shuffle".')
			return
		end
		local args = { "play", "--json" }
		if mode == "next" then
			table.insert(args, "--next")
		elseif mode == "append" then
			table.insert(args, "--append")
		elseif mode == "shuffle" then
			table.insert(args, "--shuffle")
		end
		table.insert(args, "--")
		table.insert(args, text)
		clio(args, QUICK_MS, function(run)
			replyWithState(call, run)
		end)
		return call:wait(QUICK_MS + 2000)
	end)

	tern.carly.export("control", {
		sig = '(action: "toggle" | "next" | "prev" | "stop" | "shuffle" | "repeat") -> ' .. BRIEF_SIG,
		doc = "Control playback and return the state afterwards. toggle pauses or resumes; next and prev skip (prev restarts a track more than 3 seconds in); stop stops and keeps the queue; shuffle reorders the rest of the queue; repeat cycles off, all, one.",
	}, function(action: any, cx: WindowCx, call: ExportCall)
		if not clioHere(cx, call) then
			return
		end
		local simple: { [string]: { string } } = {
			toggle = { "pause", "--json" },
			next = { "next", "--json" },
			prev = { "prev", "--json" },
			stop = { "stop", "--json" },
			shuffle = { "queue", "--shuffle", "--json" },
		}
		if action == "repeat" then
			readThen({ "status", "--json" }, cycleRepeatArgs, function(run)
				replyWithState(call, run)
			end)
		elseif type(action) == "string" and simple[action] ~= nil then
			clio(simple[action], QUICK_MS, function(run)
				replyWithState(call, run)
			end)
		else
			call:fail('Pass action "toggle", "next", "prev", "stop", "shuffle" or "repeat".')
			return
		end
		return call:wait(2 * QUICK_MS + 2000)
	end)

	tern.carly.export("volume", {
		sig = "(percent: number) -> " .. BRIEF_SIG,
		doc = "Set the playback volume to a percentage from 0 to 100.",
	}, function(percent: any, cx: WindowCx, call: ExportCall)
		if not clioHere(cx, call) then
			return
		end
		if type(percent) ~= "number" or percent ~= percent or percent < 0 or percent > 100 then
			call:fail("Pass a volume from 0 to 100.")
			return
		end
		clio({ "volume", tostring(math.floor(percent + 0.5)), "--json" }, QUICK_MS, function(run)
			replyWithState(call, run)
		end)
		return call:wait(QUICK_MS + 2000)
	end)
end
