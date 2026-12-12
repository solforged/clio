--!strict
-- Clio Tern host half.
--
-- Keeps one `clio events --jsonl` stream open and draws the `clio/now-playing` chrome
-- widget from it. Nothing runs while Clio is idle; a timer ticks once a second only while a
-- track plays. The full player is `clio player`, a TSP surface that window.luau opens.

type PlayState = "playing" | "paused" | "stopped"
type RepeatMode = "off" | "all" | "one"

-- The event stream: `connecting` until its first event, `live` while it speaks, `offline`
-- while a reconnect waits out its backoff. `lastFailure` says why the last stream ended.
type Link = "connecting" | "live" | "offline"

-- `queue_changed` refreshes. At most one `clio status --json` runs; a `queue_changed` that
-- arrives meanwhile asks for exactly one more run when it ends.
type Refresh = "idle" | "running" | "rerun"

type Track = {
	title: string,
	artist: string,
	album: string,
	lengthMs: number,
	format: string,
}

-- What the daemon last said, parsed once at the edge. The track was `positionMs` in at
-- `anchorMs` (unix milliseconds), so where it is now is that plus the time since.
type Snapshot = {
	state: PlayState,
	track: Track?,
	cursor: number?,
	queueLen: number,
	positionMs: number,
	anchorMs: number,
	volume: number,
	repeatMode: RepeatMode,
}

local WIDGET_ID = "now-playing"
local PLAYER_URL = "tern-clio:player"
local INITIAL_BACKOFF_MS = 1000
local MAX_BACKOFF_MS = 10000
local VOLUME_STEP_PCT = 5
local BAR_TEXT_MAX = 48
-- A card row holds 200 characters; stay well inside it.
local CARD_TEXT_MAX = 180

local link: Link = "connecting"
local lastFailure: string? = nil
local snapshot: Snapshot? = nil
local eventChild: Child? = nil
-- The last stderr line of the current stream attempt, for the offline card; and the last
-- line that was logged as a warning, so a daemon that stays down does not repeat itself.
local lastStderr = ""
local warnedStderr = ""
local reconnectTimer: TimerHandle? = nil
local tickTimer: TimerHandle? = nil
local reconnectDelayMs = INITIAL_BACKOFF_MS
local refresh: Refresh = "idle"
-- Counts `state` events. A refresh that finds it moved was overtaken: the stream is the
-- authority on order, so the refresh's snapshot is dropped.
local stateSerial = 0
local unloading = false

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

-- Cuts to `maxChars` characters, ellipsis included, never inside a UTF-8 sequence.
local function truncate(text: string, maxChars: number): string
	local count, bad = utf8.len(text)
	if count == nil then
		-- Process output can be anything: keep what decodes.
		text = string.sub(text, 1, (bad :: number) - 1)
		count = utf8.len(text)
	end
	if (count :: number) <= maxChars then
		return text
	end
	local firstCut = utf8.offset(text, maxChars) :: number
	return (string.gsub(string.sub(text, 1, firstCut - 1), "%s+$", "")) .. "…"
end

-- The last line of what `clio` printed to stderr, without its `clio: ` prefix; "" when none.
local function lastLine(text: string): string
	local last = ""
	for line in string.gmatch(text, "[^\r\n]+") do
		last = line
	end
	last = string.gsub(last, "^clio: ", "")
	return last
end

local function failureText(res: ProcessResult): string
	if res.timed_out then
		return "clio timed out"
	end
	local line = lastLine(res.stderr)
	if line == "" then
		return `clio exited with status {res.status}`
	end
	return truncate(line, CARD_TEXT_MAX)
end

-- The wall clock, in unix milliseconds. Luau's `os.time` ticks in whole seconds, so the
-- offset between it and the monotonic `tern.now` is bracketed instead: a reading of `s`
-- seconds puts the offset in [s*1000 - now, s*1000 + 1000 - now), and readings taken at
-- different points of a second intersect to a few milliseconds. A reading outside the
-- bracket means the clock was set or the machine slept, so the bracket starts over.
local offsetLoMs = -math.huge
local offsetHiMs = math.huge

local function sampleClock()
	local mono = tern.now()
	local floorMs = os.time() * 1000
	local lo, hi = floorMs - mono, floorMs + 1000 - mono
	if lo >= offsetHiMs or hi <= offsetLoMs then
		offsetLoMs, offsetHiMs = lo, hi
	else
		offsetLoMs, offsetHiMs = math.max(offsetLoMs, lo), math.min(offsetHiMs, hi)
	end
end

local function wallNowMs(): number
	return tern.now() + (offsetLoMs + offsetHiMs) / 2
end

-- Readings every 125 ms for just over a second cross a whole-second tick, which narrows the
-- bracket to 125 ms before a snapshot needs it; events and ticks keep narrowing it.
local function calibrateClock(readingsLeft: number)
	sampleClock()
	if readingsLeft > 0 then
		tern.timer(125, function()
			calibrateClock(readingsLeft - 1)
		end)
	end
end

local function positionMs(snap: Snapshot): number
	local pos = snap.positionMs
	if snap.state == "playing" then
		pos += math.max(0, wallNowMs() - snap.anchorMs)
	end
	local track = snap.track
	if track ~= nil and track.lengthMs > 0 then
		pos = math.min(pos, track.lengthMs)
	end
	return pos
end

local function str(value: any): string
	return if type(value) == "string" then value else ""
end

local function num(value: any, fallback: number): number
	return if type(value) == "number" then value else fallback
end

local function parseTrack(raw: any): Track?
	if type(raw) ~= "table" then
		return nil
	end
	return {
		title = str(raw.title),
		artist = str(raw.artist),
		album = str(raw.album),
		lengthMs = num(raw.length_ms, 0),
		format = str(raw.format),
	}
end

local function parseSnapshot(raw: any): Snapshot?
	if type(raw) ~= "table" or type(raw.anchor_unix_ms) ~= "number" then
		return nil
	end
	local state = raw.state
	if state ~= "playing" and state ~= "paused" and state ~= "stopped" then
		return nil
	end
	local repeatMode = raw["repeat"]
	return {
		state = state,
		track = parseTrack(raw.current),
		cursor = if type(raw.cursor) == "number" then raw.cursor else nil,
		queueLen = num(raw.queue_len, 0),
		positionMs = num(raw.position_ms, 0),
		anchorMs = raw.anchor_unix_ms,
		volume = num(raw.volume, 1),
		repeatMode = if repeatMode == "all" or repeatMode == "one" then repeatMode else "off",
	}
end

-- What a raised error says, without the `runtime error: ` Tern puts in front of it.
local function errorText(err: any): string
	return (string.gsub(tostring(err), "^runtime error: ", ""))
end

-- Runs `clio` and hands `done` the result; one that cannot start (no `clio` on the PATH) is
-- reported to `done` as a failed run, so callers' bookkeeping always completes.
local function runClio(args: { string }, done: (res: ProcessResult) -> ())
	local argv = { "clio" }
	for _, arg in args do
		table.insert(argv, arg)
	end
	local opts: ProcessOptions = { timeout_ms = 5000 }
	local startError: string? = nil
	xpcall(function()
		tern.process.run(argv, opts, done)
	end, function(err: any)
		startError = errorText(err)
	end)
	if startError ~= nil then
		tern.log.warn("could not run clio:", startError)
		done({ status = -1, stdout = "", stderr = startError, timed_out = false })
	end
end

local function stopTick()
	if tickTimer then
		tickTimer:cancel()
		tickTimer = nil
	end
end

-- Ticks only while a track plays, and each tick lands just after the playhead crosses a
-- whole second, so the clock on the widget flips with the music.
local function startTick()
	stopTick()
	local snap = snapshot
	if unloading or link ~= "live" or snap == nil or snap.state ~= "playing" or snap.track == nil then
		return
	end
	local delayMs = math.max(20, math.floor(1010 - positionMs(snap) % 1000))
	tickTimer = tern.timer(delayMs, function()
		tickTimer = nil
		sampleClock()
		tern.chrome.refresh()
		startTick()
	end)
end

local function adopt(snap: Snapshot)
	snapshot = snap
	sampleClock()
	startTick()
	tern.chrome.refresh()
end

-- Ends the running refresh; true when another `queue_changed` asked for one more.
local function finishRefresh(): boolean
	local again = refresh == "rerun"
	refresh = "idle"
	return again
end

local function requestRefresh()
	if refresh ~= "idle" then
		refresh = "rerun"
		return
	end
	refresh = "running"
	local issuedAt = stateSerial
	-- `status` answers with the snapshot alone; `queue` would also send every queued track.
	runClio({ "status", "--json" }, function(res)
		local again = finishRefresh()
		if link == "live" and stateSerial == issuedAt then
			if res.status ~= 0 then
				tern.log.warn("clio status --json failed:", failureText(res))
			else
				local ok, decoded = pcall(tern.json.decode, res.stdout)
				local snap = if ok then parseSnapshot(decoded) else nil
				if snap ~= nil then
					adopt(snap)
				else
					tern.log.warn("clio status --json: unreadable snapshot")
				end
			end
		end
		if again and link == "live" then
			requestRefresh()
		end
	end)
end

local connectEventStream: () -> ()

local function scheduleReconnect()
	local delayMs = reconnectDelayMs
	reconnectDelayMs = math.min(delayMs * 2, MAX_BACKOFF_MS)
	reconnectTimer = tern.timer(delayMs, function()
		reconnectTimer = nil
		connectEventStream()
	end)
end

-- The stream ended or never started: show Clio offline, stop ticking, try again later. A
-- daemon that stays down fails the same way at every retry; only the first is a warning.
local function goOffline(why: string)
	local repeated = why == lastFailure
	link = "offline"
	lastFailure = why
	snapshot = nil
	stopTick()
	if repeated then
		tern.log.debug("clio event stream is still down:", why)
	else
		tern.log.warn("clio event stream is down:", why)
	end
	tern.chrome.refresh()
	scheduleReconnect()
end

local function markLive()
	if link == "live" then
		return
	end
	link = "live"
	lastFailure = nil
	warnedStderr = ""
	reconnectDelayMs = INITIAL_BACKOFF_MS
	tern.chrome.refresh()
end

local function onEventLine(line: string)
	if line == "" then
		return
	end
	local ok, ev = pcall(tern.json.decode, line)
	if not ok or type(ev) ~= "table" then
		tern.log.warn("clio events: unreadable line:", truncate(line, 120))
		return
	end
	if ev.event == "state" then
		local snap = parseSnapshot(ev.snapshot)
		if snap == nil then
			tern.log.warn("clio events: unreadable snapshot")
			return
		end
		markLive()
		stateSerial += 1
		adopt(snap)
	elseif ev.event == "queue_changed" then
		markLive()
		requestRefresh()
	elseif ev.event == "error" then
		markLive()
		tern.log.warn("clio daemon error:", str(ev.message))
	end
end

connectEventStream = function()
	if unloading or eventChild ~= nil then
		return
	end
	link = "connecting"
	lastStderr = ""
	tern.chrome.refresh()
	local opts: SpawnOptions = {
		split = "lines",
		stdout = onEventLine,
		stderr = function(line: string)
			if line == "" then
				return
			end
			lastStderr = lastLine(line)
			if line == warnedStderr then
				tern.log.debug("clio events:", line)
			else
				warnedStderr = line
				tern.log.warn("clio events:", line)
			end
		end,
		exit = function(res: SpawnExit)
			eventChild = nil
			if unloading then
				return
			end
			if lastStderr ~= "" then
				goOffline(truncate(lastStderr, CARD_TEXT_MAX))
			elseif res.status == 0 then
				goOffline("The Clio daemon closed the connection.")
			else
				goOffline(`clio events exited with status {res.status}`)
			end
		end,
	}
	local ok, childOrErr = pcall(tern.process.spawn, { "clio", "events", "--jsonl" }, opts)
	if ok then
		eventChild = childOrErr
	else
		goOffline(`could not start clio: {errorText(childOrErr)}`)
	end
end

-- Retry: reconnect now instead of when the backoff ends. Does nothing while an attempt is
-- already running.
local function reconnectNow()
	if link ~= "offline" then
		return
	end
	if reconnectTimer then
		reconnectTimer:cancel()
		reconnectTimer = nil
	end
	reconnectDelayMs = INITIAL_BACKOFF_MS
	connectEventStream()
end

local function button(id: string, label: string): WidgetCardButton
	return { id = id, label = label }
end

local function openPlayerRow(): WidgetCardRow
	return {
		id = "player",
		label = "Library",
		text = "Browse and queue music",
		actions = { button("open_player", "Open player") },
	}
end

local function connectingView(): WidgetView
	return {
		text = "Clio",
		tone = "muted",
		card = { { id = "status", label = "Status", text = "Connecting…", tone = "muted" } },
	}
end

local function offlineView(why: string, retrying: boolean): WidgetView
	local status: WidgetCardRow = {
		id = "status",
		label = "Status",
		text = if retrying then "Reconnecting…" else "Disconnected",
		tone = "error",
	}
	if not retrying then
		status.actions = { button("retry", "Retry") }
	end
	local reason: WidgetCardRow = { id = "reason", label = "Reason", text = why, tone = "muted" }
	return { text = "Clio offline", icon = "warn", tone = "error", card = { status, reason } }
end

local function idleView(snap: Snapshot?): WidgetView
	local queued = if snap then snap.queueLen else 0
	local queueRow: WidgetCardRow
	if queued > 0 then
		queueRow = {
			id = "queue",
			label = "Queue",
			text = plural(queued, "track"),
			actions = { button("resume", "Resume") },
		}
	else
		queueRow = { id = "queue", label = "Queue", text = "Empty", tone = "muted" }
	end
	return { text = "Clio", tone = "muted", card = { queueRow, openPlayerRow() } }
end

local function playingView(snap: Snapshot, track: Track): WidgetView
	local playing = snap.state == "playing"
	local pos = positionMs(snap)
	local headline = if track.artist ~= "" then `{track.artist} — {track.title}` else track.title

	local clock = formatDuration(pos)
	local fraction: number? = nil
	if track.lengthMs > 0 then
		clock ..= ` / {formatDuration(track.lengthMs)}`
		fraction = math.clamp(pos / track.lengthMs, 0, 1)
	end
	if track.format ~= "" then
		clock ..= ` · {string.upper(track.format)}`
	end

	local place = (snap.cursor or -1) + 1
	local volumePct = math.floor(snap.volume * 100 + 0.5)

	local rows: { WidgetCardRow } = {
		{
			id = "track",
			label = "Now",
			text = truncate(track.title, CARD_TEXT_MAX),
			tone = if playing then "accent" else "muted",
			actions = { button("prev", "Prev"), button("toggle", if playing then "Pause" else "Play"), button("next", "Next") },
		},
	}
	local from = if track.artist ~= "" and track.album ~= ""
		then `{track.artist} — {track.album}`
		else track.artist .. track.album
	if from ~= "" then
		table.insert(rows, { id = "from", label = "Album", text = truncate(from, CARD_TEXT_MAX) })
	end
	table.insert(rows, { id = "time", label = "Time", text = clock, tone = "muted" })
	table.insert(rows, {
		id = "queue",
		label = "Queue",
		text = `{place}/{snap.queueLen} · repeat {snap.repeatMode}`,
		actions = { button("shuffle", "Shuffle"), button("repeat", "Repeat") },
	})
	table.insert(rows, {
		id = "volume",
		label = "Volume",
		text = `{volumePct}%`,
		actions = { button("vol_down", "−"), button("vol_up", "+") },
	})
	table.insert(rows, {
		id = "player",
		label = "Player",
		text = if playing then "Playing" else "Paused",
		actions = { button("stop", "Stop"), button("open_player", "Open player") },
	})

	return {
		text = truncate(headline, BAR_TEXT_MAX),
		icon = if playing then "play" else "pause",
		tone = if playing then "accent" else "muted",
		value = fraction,
		card = rows,
	}
end

local function currentView(): WidgetView
	local snap = snapshot
	if link == "live" then
		local track = if snap then snap.track else nil
		if snap ~= nil and track ~= nil and snap.state ~= "stopped" then
			return playingView(snap, track)
		end
		return idleView(snap)
	end
	local why = lastFailure
	if why ~= nil then
		return offlineView(why, link == "connecting")
	end
	return connectingView()
end

local styles: { WidgetStyle } = { "bar", "text", "ring" }
local widget: WidgetSpec = {
	name = "Clio now playing",
	description = "Current track, progress and playback controls from Clio",
	icon = "play",
	styles = styles,
	render = function(_pane): WidgetView?
		return currentView()
	end,
}
tern.chrome.widget(WIDGET_ID, widget)

local function nextRepeat(mode: RepeatMode): RepeatMode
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

-- Runs a card button's `clio` command. The effect `cx` stays valid, so a failure toasts in
-- the window that clicked, after the process ends.
local function perform(cx: EffectCx, what: string, args: { string })
	runClio(args, function(res)
		if res.status ~= 0 then
			cx:toast("error", `Could not {what}`, failureText(res))
		end
	end)
end

tern.on("widget_action", function(ev: WidgetActionEvent, cx: EffectCx): boolean
	if ev.widget ~= WIDGET_ID then
		return false
	end
	local act = ev.act
	local snap = snapshot
	if act == "toggle" then
		perform(cx, "play or pause", { "pause" })
	elseif act == "prev" then
		perform(cx, "go to the previous track", { "prev" })
	elseif act == "next" then
		perform(cx, "skip to the next track", { "next" })
	elseif act == "stop" then
		perform(cx, "stop playback", { "stop" })
	elseif act == "resume" then
		perform(cx, "resume playback", { "play" })
	elseif act == "shuffle" then
		perform(cx, "shuffle the queue", { "queue", "--shuffle" })
	elseif act == "repeat" or act == "vol_down" or act == "vol_up" then
		-- These start from what is playing; the stream may have dropped since the card drew.
		if snap == nil then
			cx:toast("error", "Clio is offline", "Try again once it reconnects.")
		elseif act == "repeat" then
			perform(cx, "change repeat", { "queue", "--repeat", nextRepeat(snap.repeatMode) })
		else
			local pct = steppedVolumePct(snap.volume, if act == "vol_up" then 1 else -1)
			perform(cx, "change the volume", { "volume", tostring(pct) })
		end
	elseif act == "open_player" then
		-- The host cannot lay out panes; the window half claims this link and opens the surface.
		cx:open(PLAYER_URL)
	elseif act == "retry" then
		reconnectNow()
	else
		return false
	end
	return true
end)

tern.on("unload", function(_cx: EffectCx)
	unloading = true
	stopTick()
	if reconnectTimer then
		reconnectTimer:cancel()
		reconnectTimer = nil
	end
	if eventChild then
		eventChild:kill("terminate")
		eventChild = nil
	end
end)

calibrateClock(9)
connectEventStream()
