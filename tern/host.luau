--!strict
-- Clio Tern host half.
-- Maintains a single streaming `clio events --jsonl` connection to feed both
-- the `clio/now-playing` chrome widget (with live progress + hover card actions)
-- and any open `clio.player` host blocks with zero polling when idle.

local ui = tern.ui

type QueueEntry = {
	track_id: number,
	release_id: number,
	rel_path: string,
	title: string,
	artist: string,
	album_artist: string,
	album: string,
	idiom: string,
	disc_number: number?,
	track_number: number?,
	length_ms: number,
	format: string,
}

type PlaybackSnapshot = {
	state: string,
	current: QueueEntry?,
	cursor: number?,
	queue_len: number,
	position_ms: number,
	anchor_unix_ms: number,
	volume: number,
	["repeat"]: string,
	backend: string,
}

type ReleaseRow = {
	id: number,
	title: string,
	album_artist: string,
	year: number?,
	idiom: string,
	track_count: number,
	total_length_ms: number,
	formats: { string },
	missing_tracks: number,
}

type TrackRow = {
	id: number,
	release_id: number,
	title: string,
	artist: string,
	album: string,
	disc_number: number?,
	track_number: number?,
	year: number?,
	length_ms: number,
	format: string,
	missing: boolean,
}

type PlayerState = {
	tab: string,
	query: string,
	appliedQuery: string,
	searchFocused: boolean,
	releases: { ReleaseRow },
	tracks: { TrackRow },
	selectedRelease: string?,
	selectedTrack: string?,
	selectedQueue: string?,
	note: string,
	noteError: boolean,
}

local snapshot: PlaybackSnapshot? = nil
local snapshotAtMs: number = 0
local queueEntries: { QueueEntry } = {}
local activeBlocks: { [number]: BlockCx } = {}

local eventChild: Child? = nil
local reconnectTimer: TimerHandle? = nil
local tickTimer: TimerHandle? = nil
local reconnectDelayMs: number = 1000
local unloading: boolean = false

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

local function formatTrackNum(disc: number?, track: number?): string
	if disc and disc > 1 and track then
		return string.format("%d-%02d", disc, track)
	elseif track then
		return string.format("%02d", track)
	end
	return "--"
end

local function truncateText(text: string, maxLen: number): string
	if #text <= maxLen or maxLen < 4 then
		return text
	end
	return string.sub(text, 1, maxLen - 1) .. "…"
end

local function extrapolatedPosMs(): number
	local snap = snapshot
	if not snap then
		return 0
	end
	local base = snap.position_ms or 0
	if snap.state == "playing" then
		base += math.max(0, tern.now() - snapshotAtMs)
	end
	if snap.current and snap.current.length_ms and snap.current.length_ms > 0 then
		return math.min(base, snap.current.length_ms)
	end
	return base
end

local function playbackFraction(): number
	local snap = snapshot
	if not snap or not snap.current or not snap.current.length_ms or snap.current.length_ms <= 0 then
		return 0
	end
	return math.clamp(extrapolatedPosMs() / snap.current.length_ms, 0, 1)
end

local function renderAllBlocks()
	for _, blockCx in activeBlocks do
		blockCx:render()
	end
end

local function stopTickTimer()
	if tickTimer then
		tickTimer:cancel()
		tickTimer = nil
	end
end

local function ensureTickTimer()
	if unloading then
		return
	end
	local snap = snapshot
	if not snap or snap.state ~= "playing" then
		stopTickTimer()
		return
	end
	if tickTimer then
		return
	end
	local function onTick()
		tickTimer = nil
		if unloading then
			return
		end
		if snapshot and snapshot.state == "playing" then
			tern.chrome.refresh()
			renderAllBlocks()
			tickTimer = tern.timer(1000, onTick)
		end
	end
	tickTimer = tern.timer(1000, onTick)
end

local function runClio(args: { string }, onDone: ((ProcessResult) -> ())?)
	if tern.runtime.os == "ios" then
		return
	end
	local argv = { "clio" }
	for _, arg in args do
		table.insert(argv, arg)
	end
	local ok, err = pcall(tern.process.run, argv, { timeout_ms = 5000 }, function(res)
		if onDone then
			onDone(res)
		end
	end)
	if not ok then
		tern.log.warn("clio command failed to spawn:", err)
	end
end

local function refreshQueueSnapshot()
	runClio({ "queue", "--json" }, function(res)
		if res.status ~= 0 then
			return
		end
		local ok, decoded = pcall(tern.json.decode, res.stdout)
		if not ok or type(decoded) ~= "table" then
			return
		end
		if type(decoded.snapshot) == "table" then
			snapshot = decoded.snapshot :: PlaybackSnapshot
			snapshotAtMs = tern.now()
		end
		if type(decoded.queue) == "table" then
			queueEntries = decoded.queue :: { QueueEntry }
		end
		ensureTickTimer()
		tern.chrome.refresh()
		renderAllBlocks()
	end)
end

local function connectEventStream()
	if unloading or tern.runtime.os == "ios" then
		return
	end
	if eventChild then
		return
	end
	local ok, childOrErr = pcall(tern.process.spawn, { "clio", "events", "--jsonl" }, {
		split = "lines",
		stdout = function(line: string)
			if line == "" then
				return
			end
			local decodedOk, ev = pcall(tern.json.decode, line)
			if not decodedOk or type(ev) ~= "table" then
				return
			end
			reconnectDelayMs = 1000
			if ev.event == "state" and type(ev.snapshot) == "table" then
				snapshot = ev.snapshot :: PlaybackSnapshot
				snapshotAtMs = tern.now()
				ensureTickTimer()
				tern.chrome.refresh()
				renderAllBlocks()
			elseif ev.event == "queue_changed" then
				refreshQueueSnapshot()
			elseif ev.event == "error" and type(ev.message) == "string" then
				tern.log.warn("clio daemon error:", ev.message)
			end
		end,
		exit = function(_res: SpawnExit)
			eventChild = nil
			if unloading then
				return
			end
			local delay = reconnectDelayMs
			reconnectDelayMs = math.min(reconnectDelayMs * 2, 10000)
			reconnectTimer = tern.timer(delay, function()
				reconnectTimer = nil
				connectEventStream()
			end)
		end,
	})
	if ok then
		eventChild = childOrErr :: Child
		refreshQueueSnapshot()
	else
		tern.log.warn("could not start `clio events --jsonl`:", childOrErr)
		local delay = reconnectDelayMs
		reconnectDelayMs = math.min(reconnectDelayMs * 2, 10000)
		reconnectTimer = tern.timer(delay, function()
			reconnectTimer = nil
			connectEventStream()
		end)
	end
end

-- Host chrome widget: `clio/now-playing`
tern.chrome.widget("now-playing", {
	name = "Clio Now Playing",
	description = "Current track, progress, and playback controls from Clio",
	icon = "play",
	styles = { "text", "bar", "ring" },
	render = function(_pane): WidgetView?
		local snap = snapshot
		if not snap or not snap.current then
			return nil
		end
		local track = snap.current
		local isPlaying = snap.state == "playing"
		local isPaused = snap.state == "paused"
		if not isPlaying and not isPaused then
			return nil
		end

		local label = if track.artist ~= ""
			then `{track.artist} — {track.title}`
			else track.title
		local posText = `{formatDuration(extrapolatedPosMs())} / {formatDuration(track.length_ms)}`
		local curIdx = if snap.cursor ~= nil then snap.cursor + 1 else 0
		local volPct = math.floor((snap.volume or 1) * 100 + 0.5)

		local cardRows: { WidgetCardRow } = {
			{
				id = "track",
				label = "Track",
				text = truncateText(track.title, 180),
				tone = if isPlaying then "accent" else "muted",
				actions = {
					{ id = "prev", label = "Prev" },
					{ id = "toggle", label = if isPlaying then "Pause" else "Play" },
					{ id = "next", label = "Next" },
				},
			},
			{
				id = "artist",
				label = "Artist",
				text = truncateText(track.artist, 180),
			},
			{
				id = "album",
				label = "Album",
				text = truncateText(track.album, 180),
			},
			{
				id = "progress",
				label = "Time",
				text = `{posText} · {string.upper(track.format)}`,
				tone = "muted",
			},
			{
				id = "queue",
				label = "Queue",
				text = `{curIdx}/{snap.queue_len} · repeat {snap["repeat"]} · vol {volPct}%`,
				actions = {
					{ id = "shuffle", label = "Shuffle" },
					{ id = "stop", label = "Stop" },
				},
			},
		}

		return {
			text = truncateText(label, 48),
			icon = if isPlaying then "play" else "pause",
			tone = if isPlaying then "accent" else "muted",
			command = "plugin.clio.play-pause",
			value = playbackFraction(),
			card = cardRows,
		}
	end,
})

tern.on("widget_action", function(ev: WidgetActionEvent, _cx: EffectCx)
	if ev.widget ~= "now-playing" then
		return
	end
	if ev.act == "toggle" then
		runClio({ "pause" }, nil)
	elseif ev.act == "prev" then
		runClio({ "prev" }, nil)
	elseif ev.act == "next" then
		runClio({ "next" }, nil)
	elseif ev.act == "shuffle" then
		runClio({ "queue", "--shuffle" }, nil)
	elseif ev.act == "stop" then
		runClio({ "stop" }, nil)
	end
end)

local function nextRepeatMode(cur: string): string
	if cur == "off" then
		return "all"
	elseif cur == "all" then
		return "one"
	end
	return "off"
end

local function fetchLibrary(state: PlayerState, cx: BlockCx)
	local query = state.query
	local relArgs = { "ls", "--albums", "--limit", "250", "--json" }
	local trArgs = { "ls", "--limit", "250", "--json" }
	if query ~= "" then
		table.insert(relArgs, query)
		table.insert(trArgs, query)
	end
	runClio(relArgs, function(res)
		if res.status == 0 then
			local ok, rows = pcall(tern.json.decode, res.stdout)
			if ok and type(rows) == "table" then
				state.releases = rows :: { ReleaseRow }
				state.appliedQuery = query
				state.noteError = false
				local found = false
				if state.selectedRelease then
					for _, r in state.releases do
						if "r" .. tostring(r.id) == state.selectedRelease then
							found = true
							break
						end
					end
				end
				if not found then
					state.selectedRelease = if #state.releases > 0 then "r" .. tostring(state.releases[1].id) else nil
				end
				cx:render()
			end
		else
			local err = (res.stderr:gsub("^%s+", ""):gsub("%s+$", ""))
			state.note = if err ~= "" then err else "Failed to query releases"
			state.noteError = true
			cx:render()
		end
	end)
	runClio(trArgs, function(res)
		if res.status == 0 then
			local ok, rows = pcall(tern.json.decode, res.stdout)
			if ok and type(rows) == "table" then
				state.tracks = rows :: { TrackRow }
				local found = false
				if state.selectedTrack then
					for _, t in state.tracks do
						if "t" .. tostring(t.id) == state.selectedTrack then
							found = true
							break
						end
					end
				end
				if not found then
					state.selectedTrack = if #state.tracks > 0 then "t" .. tostring(state.tracks[1].id) else nil
				end
				cx:render()
			end
		end
	end)
end

local function utf16Len(s: string): number
	local count = 0
	for _, cp in utf8.codes(s) do
		count += if cp > 0xFFFF then 2 else 1
	end
	return count
end

local function removeLastChar(s: string): string
	if s == "" then
		return s
	end
	local lastPos = 1
	for pos in utf8.codes(s) do
		lastPos = pos
	end
	return string.sub(s, 1, lastPos - 1)
end

local function selectedIndexInList(ids: { string }, currentId: string?): number
	if currentId then
		for i, id in ids do
			if id == currentId then
				return i
			end
		end
	end
	return 1
end

local function moveRowSelection(state: PlayerState, delta: number)
	local ids: { string } = {}
	if state.tab == "queue" then
		for i = 1, #queueEntries do
			table.insert(ids, "q" .. tostring(i))
		end
		if #ids == 0 then
			return
		end
		local idx = math.clamp(selectedIndexInList(ids, state.selectedQueue) + delta, 1, #ids)
		state.selectedQueue = ids[idx]
	elseif state.tab == "releases" then
		for _, r in state.releases do
			table.insert(ids, "r" .. tostring(r.id))
		end
		if #ids == 0 then
			return
		end
		local idx = math.clamp(selectedIndexInList(ids, state.selectedRelease) + delta, 1, #ids)
		state.selectedRelease = ids[idx]
	else
		for _, t in state.tracks do
			table.insert(ids, "t" .. tostring(t.id))
		end
		if #ids == 0 then
			return
		end
		local idx = math.clamp(selectedIndexInList(ids, state.selectedTrack) + delta, 1, #ids)
		state.selectedTrack = ids[idx]
	end
end

local function playSelectedRow(state: PlayerState, extraFlag: string?)
	if state.tab == "queue" then
		if not state.selectedQueue then
			return
		end
		local idx = tonumber(string.match(state.selectedQueue, "^q(%d+)$"))
		if idx then
			runClio({ "play", "--index", tostring(idx) }, nil)
		end
	elseif state.tab == "releases" then
		if not state.selectedRelease then
			return
		end
		local id = string.match(state.selectedRelease, "^r(%d+)$")
		if id then
			local args = { "play", "--release", id }
			if extraFlag then
				table.insert(args, extraFlag)
			end
			runClio(args, nil)
		end
	else
		if not state.selectedTrack then
			return
		end
		local id = string.match(state.selectedTrack, "^t(%d+)$")
		if id then
			local args = { "play", "--track", id }
			if extraFlag then
				table.insert(args, extraFlag)
			end
			runClio(args, nil)
		end
	end
end

local function buildHead(state: PlayerState): Node
	local snap = snapshot
	local stateLabel = "Stopped"
	local stateTone = "muted"
	if snap and snap.state == "playing" then
		stateLabel = "Playing"
		stateTone = "accent"
	elseif snap and snap.state == "paused" then
		stateLabel = "Paused"
		stateTone = "pending"
	end
	local meta = `{#state.releases} release(s) · {#state.tracks} track(s)`
	return ui.node("row", { key = "head", justify = "between", align = "center" }, {
		ui.node("row", { key = "left", align = "baseline", gap = "md" }, {
			ui.text({ ui.span("Clio", "title") }),
			ui.text({ ui.span(meta, "muted") }),
		}),
		ui.node("row", { key = "right", align = "center", gap = "sm" }, {
			ui.badge(stateLabel, stateTone),
			ui.button("Refresh", {
				key = "refresh",
				icon = "repeat",
				variant = "quiet",
				size = "md",
				keys = { "R" },
				actions = { click = "refresh" },
			}),
		}),
	})
end

local function buildStats(): Node
	local snap = snapshot
	local nowTitle = "Idle"
	local nowSub = "Pick a release or track to play"
	local nowTone: string? = nil
	local posVal = "0:00 / 0:00"
	local posSub = "Stopped"
	local queueVal = "Empty"
	local queueSub = "Repeat: off"
	local volVal = "100%"
	local volSub = "Backend: mpv"

	if snap then
		local volPct = math.floor((snap.volume or 1) * 100 + 0.5)
		volVal = `{volPct}%`
		volSub = `Backend: {snap.backend or "mpv"}`
		queueSub = `Repeat: {snap["repeat"] or "off"}`
		if snap.queue_len > 0 then
			local curIdx = if snap.cursor ~= nil then snap.cursor + 1 else 0
			queueVal = `{curIdx} / {snap.queue_len}`
		end
		if snap.current then
			nowTitle = snap.current.title
			nowSub = `{snap.current.artist} · {snap.current.album}`
			if snap.state == "playing" then
				nowTone = "accent"
			end
			local pos = extrapolatedPosMs()
			posVal = `{formatDuration(pos)} / {formatDuration(snap.current.length_ms)}`
			posSub = `{string.upper(snap.current.format)} · {math.floor(playbackFraction() * 100 + 0.5)}%`
		end
	end

	local node = ui.stats({
		{ label = "Now Playing", value = nowTitle, sub = nowSub, tone = nowTone },
		{ label = "Position", value = ui.span(posVal, "mono"), sub = posSub },
		{ label = "Queue", value = ui.span(queueVal, "mono"), sub = queueSub },
		{ label = "Volume", value = ui.span(volVal, "mono"), sub = volSub },
	})
	local p: { [string]: any } = node.p or {}
	p.key = "stats"
	node.p = p
	return node
end

local function buildActiveTable(state: PlayerState): Node
	local snap = snapshot
	if state.tab == "queue" then
		local rows: { TableRow } = {}
		for i, entry in queueEntries do
			local dot: string? = nil
			if snap and snap.cursor == i - 1 then
				dot = if snap.state == "playing" then "accent" elseif snap.state == "paused" then "pending" else "muted"
			end
			table.insert(rows, {
				id = "q" .. tostring(i),
				cells = {
					tostring(i),
					if dot then { text = entry.title, dot = dot } else entry.title,
					entry.artist,
					entry.album,
					formatDuration(entry.length_ms),
				},
			})
		end
		local selectedRow = state.selectedQueue
		if not selectedRow and snap and snap.cursor ~= nil then
			selectedRow = "q" .. tostring(snap.cursor + 1)
		end
		local tbl = ui.table({
			{ id = "pos", head = "#", align = "end", mono = true, priority = 4 },
			{ id = "title", head = "Track", grow = 1, priority = 6 },
			{ id = "artist", head = "Artist", priority = 5 },
			{ id = "album", head = "Release", priority = 4 },
			{ id = "len", head = "Length", align = "end", mono = true, priority = 4 },
		}, rows, {
			selectable = true,
			selected = selectedRow,
			empty = "Queue is empty — switch to Releases or Tracks and press Enter to play.",
		})
		local p: { [string]: any } = tbl.p or {}
		p.key = "queue_table"
		tbl.p = p
		return tbl
	elseif state.tab == "releases" then
		local playingRel = if snap and snap.current then snap.current.release_id else nil
		local rows: { TableRow } = {}
		for _, rel in state.releases do
			local dot: string? = nil
			if playingRel == rel.id and snap then
				dot = if snap.state == "playing" then "accent" elseif snap.state == "paused" then "pending" else "muted"
			end
			local year = if rel.year then tostring(rel.year) else "----"
			table.insert(rows, {
				id = "r" .. tostring(rel.id),
				cells = {
					if dot then { text = rel.title, dot = dot } else rel.title,
					rel.album_artist,
					year,
					{ badge = { text = rel.idiom, tone = if rel.idiom == "score" then "accent" elseif rel.idiom == "classical" then "info" else "neutral" } },
					tostring(rel.track_count),
					formatDuration(rel.total_length_ms),
				},
			})
		end
		local tbl = ui.table({
			{ id = "title", head = "Release", grow = 1, priority = 6 },
			{ id = "artist", head = "Artist", priority = 5 },
			{ id = "year", head = "Year", align = "end", mono = true, priority = 4 },
			{ id = "idiom", head = "Idiom", priority = 3 },
			{ id = "tracks", head = "Tracks", align = "end", mono = true, priority = 3 },
			{ id = "len", head = "Length", align = "end", mono = true, priority = 4 },
		}, rows, {
			selectable = true,
			selected = state.selectedRelease,
			empty = "No releases match the current filter.",
		})
		local p: { [string]: any } = tbl.p or {}
		p.key = "releases_table"
		tbl.p = p
		return tbl
	else
		local playingTrack = if snap and snap.current then snap.current.track_id else nil
		local rows: { TableRow } = {}
		for _, tr in state.tracks do
			local dot: string? = nil
			if playingTrack == tr.id and snap then
				dot = if snap.state == "playing" then "accent" elseif snap.state == "paused" then "pending" else "muted"
			end
			table.insert(rows, {
				id = "t" .. tostring(tr.id),
				cells = {
					formatTrackNum(tr.disc_number, tr.track_number),
					if dot then { text = tr.title, dot = dot } else tr.title,
					tr.artist,
					tr.album,
					formatDuration(tr.length_ms),
					string.upper(tr.format),
				},
			})
		end
		local tbl = ui.table({
			{ id = "num", head = "#", align = "end", mono = true, priority = 3 },
			{ id = "title", head = "Title", grow = 1, priority = 6 },
			{ id = "artist", head = "Artist", priority = 5 },
			{ id = "album", head = "Release", priority = 4 },
			{ id = "len", head = "Length", align = "end", mono = true, priority = 4 },
			{ id = "fmt", head = "Fmt", mono = true, priority = 2 },
		}, rows, {
			selectable = true,
			selected = state.selectedTrack,
			empty = "No tracks match the current filter.",
		})
		local p: { [string]: any } = tbl.p or {}
		p.key = "tracks_table"
		tbl.p = p
		return tbl
	end
end

local function buildDock(state: PlayerState): Node
	local snap = snapshot
	local isPlaying = snap ~= nil and snap.state == "playing"
	local repeatMode = if snap then snap["repeat"] else "off"
	local progLabel = "Stopped · nothing queued"
	if snap and snap.current then
		progLabel = `{formatDuration(extrapolatedPosMs())} / {formatDuration(snap.current.length_ms)} · {snap.current.artist} — {snap.current.title}`
	end
	local prog = ui.progress(playbackFraction(), progLabel)
	local progProps: { [string]: any } = prog.p or {}
	progProps.key = "progress"
	prog.p = progProps

	local controls = ui.node("row", { key = "controls", justify = "between", align = "center", wrap = true, gap = "sm" }, {
		ui.node("row", { key = "left", gap = "xs" }, {
			ui.button("Prev", { key = "prev", icon = "frame-prev", size = "md", keys = { "b" }, actions = { click = "prev" } }),
			ui.button(if isPlaying then "Pause" else "Play", {
				key = "toggle",
				icon = if isPlaying then "pause" else "play",
				variant = "primary",
				size = "md",
				keys = { "space" },
				actions = { click = "toggle" },
			}),
			ui.button("Next", { key = "next", icon = "frame-next", size = "md", keys = { "n" }, actions = { click = "next" } }),
			ui.button("Stop", { key = "stop", icon = "stop", variant = "quiet", size = "md", actions = { click = "stop" } }),
		}),
		ui.node("row", { key = "right", gap = "xs" }, {
			ui.button("Shuffle", { key = "shuffle", variant = "quiet", size = "md", keys = { "s" }, actions = { click = "shuffle" } }),
			ui.button(`Repeat: {repeatMode}`, { key = "repeat", icon = "repeat", variant = "quiet", size = "md", keys = { "r" }, actions = { click = "repeat" } }),
			ui.button("−", { key = "vol_down", variant = "quiet", size = "md", keys = { "-" }, actions = { click = "vol_down" } }),
			ui.button("+", { key = "vol_up", variant = "quiet", size = "md", keys = { "+" }, actions = { click = "vol_up" } }),
		}),
	})

	local keySpans = if state.searchFocused
		then { ui.span("enter", "key"), ui.span(" apply filter  ", "muted"), ui.span("esc", "key"), ui.span(" done", "muted") }
		else {
			ui.span("tab", "key"), ui.span(" views  ", "muted"),
			ui.span("/", "key"), ui.span(" filter  ", "muted"),
			ui.span("j", "key"), ui.span("k", "key"), ui.span(" move  ", "muted"),
			ui.span("enter", "key"), ui.span(" play  ", "muted"),
			ui.span("a", "key"), ui.span(" append  ", "muted"),
			ui.span("space", "key"), ui.span(" pause  ", "muted"),
			ui.span("b", "key"), ui.span("n", "key"), ui.span(" prev/next", "muted"),
		}
	local noteSpan = if state.note == ""
		then ui.span("Live via clio daemon", "muted")
		elseif state.noteError then ui.span(state.note, "error")
		else ui.span(state.note, "muted")

	local legend = ui.node("row", { key = "legend", justify = "between", align = "center" }, {
		ui.text(keySpans),
		ui.text({ noteSpan }),
	})

	return ui.col({ prog, controls, legend })
end

local playerBlock: BlockDef<PlayerState> = {
	mode = "screen",
	font = "sans",

	init = function(cx: BlockCx, args: { string }, saved: any): PlayerState
		activeBlocks[cx.pane] = cx
		local initialQuery = table.concat(args, " ")
		if initialQuery == "" and type(saved) == "table" and type(saved.query) == "string" then
			initialQuery = saved.query
		end
		local initialTab = "queue"
		if type(saved) == "table" and type(saved.tab) == "string" then
			initialTab = saved.tab
		elseif initialQuery ~= "" then
			initialTab = "releases"
		end
		local state: PlayerState = {
			tab = initialTab,
			query = initialQuery,
			appliedQuery = initialQuery,
			searchFocused = false,
			releases = {},
			tracks = {},
			selectedRelease = nil,
			selectedTrack = nil,
			selectedQueue = nil,
			note = "",
			noteError = false,
		}
		refreshQueueSnapshot()
		fetchLibrary(state, cx)
		return state
	end,

	title = function(_state: PlayerState): string
		local snap = snapshot
		if snap and snap.current then
			return `Clio · {snap.current.title}`
		end
		return "Clio Player"
	end,

	view = function(state: PlayerState, _cx: BlockCx): BlockView
		local tabs = ui.node("tabs", {
			key = "nav",
			active = state.tab,
			items = {
				{ id = "queue", label = { ui.span("Queue "), ui.span(tostring(#queueEntries), "muted") } },
				{ id = "releases", label = { ui.span("Releases "), ui.span(tostring(#state.releases), "muted") } },
				{ id = "tracks", label = { ui.span("Tracks "), ui.span(tostring(#state.tracks), "muted") } },
			},
		})

		local children: { Node } = { buildHead(state), buildStats(), tabs }
		if state.tab ~= "queue" then
			local filterNote = if state.appliedQuery == "" then "All library items" else `Filter: {state.appliedQuery}`
			local search = ui.node("input", {
				key = "search",
				icon = "search",
				text = state.query,
				cursor = utf16Len(state.query),
				placeholder = "Filter library (e.g. composer:bach year:1990s)…",
				clear = true,
				keys = { "/" },
				grow = 1,
				basis = 0,
			})
			table.insert(children, ui.node("row", { key = "toolbar", justify = "between", align = "center", gap = "md" }, {
				search,
				ui.text({ ui.span(filterNote, "muted") }),
			}))
		end
		table.insert(children, buildActiveTable(state))

		return {
			main = ui.col(children),
			dock = buildDock(state),
		}
	end,

	key = function(state: PlayerState, key: Key, cx: BlockCx): boolean?
		if state.searchFocused then
			if key.name == "escape" then
				state.searchFocused = false
				cx:frame({ { "focus", tern.json.null } })
				return true
			elseif key.name == "enter" then
				state.searchFocused = false
				cx:frame({ { "focus", tern.json.null } })
				fetchLibrary(state, cx)
				return true
			elseif key.name == "backspace" then
				state.query = removeLastChar(state.query)
				return true
			elseif key.name == "paste" and key.text then
				state.query ..= (key.text:gsub("[\r\n]+", " "))
				return true
			elseif key.text and not key.ctrl and not key.meta and not key.alt then
				state.query ..= key.text
				return true
			end
			return false
		end

		if key.name == "tab" then
			local order = { "queue", "releases", "tracks" }
			local idx = 1
			for i, t in order do
				if t == state.tab then
					idx = i
				end
			end
			local nextIdx = if key.shift then ((idx - 2) % #order) + 1 else (idx % #order) + 1
			state.tab = order[nextIdx]
			return true
		elseif key.name == "/" and state.tab ~= "queue" then
			state.searchFocused = true
			cx:frame({ { "focus", "main.toolbar.search" } })
			return true
		elseif key.name == "j" or key.name == "down" then
			moveRowSelection(state, 1)
			return true
		elseif key.name == "k" or key.name == "up" then
			moveRowSelection(state, -1)
			return true
		elseif key.name == "enter" then
			playSelectedRow(state, nil)
			return true
		elseif key.name == "a" and state.tab ~= "queue" then
			playSelectedRow(state, "--append")
			state.note = "Appended to queue"
			state.noteError = false
			return true
		elseif key.name == "space" then
			runClio({ "pause" }, nil)
			return true
		elseif key.name == "n" then
			runClio({ "next" }, nil)
			return true
		elseif key.name == "b" then
			runClio({ "prev" }, nil)
			return true
		elseif key.name == "s" then
			runClio({ "queue", "--shuffle" }, nil)
			return true
		elseif key.name == "r" then
			local cur = if snapshot then snapshot["repeat"] else "off"
			runClio({ "queue", "--repeat", nextRepeatMode(cur) }, nil)
			return true
		elseif key.name == "-" then
			local cur = if snapshot then snapshot.volume else 1.0
			runClio({ "volume", tostring(math.max(0, math.floor((cur - 0.05) * 100 + 0.5))) }, nil)
			return true
		elseif key.name == "+" or key.name == "=" then
			local cur = if snapshot then snapshot.volume else 1.0
			runClio({ "volume", tostring(math.min(100, math.floor((cur + 0.05) * 100 + 0.5))) }, nil)
			return true
		elseif key.name == "R" then
			refreshQueueSnapshot()
			fetchLibrary(state, cx)
			return true
		elseif key.name == "escape" and state.appliedQuery ~= "" then
			state.query = ""
			state.appliedQuery = ""
			fetchLibrary(state, cx)
			return true
		end
		return false
	end,

	event = function(state: PlayerState, ev: UiEvent, cx: BlockCx)
		if ev.ev == "select" then
			if ev.id == "main.nav" and type(ev.item) == "string" then
				state.tab = ev.item
				if state.tab == "queue" and state.searchFocused then
					state.searchFocused = false
					cx:frame({ { "focus", tern.json.null } })
				end
			elseif ev.id == "main.queue_table" and type(ev.item) == "string" then
				state.selectedQueue = ev.item
			elseif ev.id == "main.releases_table" and type(ev.item) == "string" then
				state.selectedRelease = ev.item
			elseif ev.id == "main.tracks_table" and type(ev.item) == "string" then
				state.selectedTrack = ev.item
			end
		elseif ev.ev == "activate" then
			if ev.id == "main.queue_table" and type(ev.item) == "string" then
				state.selectedQueue = ev.item
				playSelectedRow(state, nil)
			elseif ev.id == "main.releases_table" and type(ev.item) == "string" then
				state.selectedRelease = ev.item
				playSelectedRow(state, nil)
			elseif ev.id == "main.tracks_table" and type(ev.item) == "string" then
				state.selectedTrack = ev.item
				playSelectedRow(state, nil)
			end
		elseif ev.ev == "focus" and ev.id == "main.toolbar.search" then
			state.searchFocused = true
			cx:frame({ { "focus", "main.toolbar.search" } })
		elseif ev.ev == "action" then
			if ev.act == "clear" and ev.id == "main.toolbar.search" then
				state.query = ""
				state.appliedQuery = ""
				state.searchFocused = false
				cx:frame({ { "focus", tern.json.null } })
				fetchLibrary(state, cx)
			elseif ev.act == "toggle" then
				runClio({ "pause" }, nil)
			elseif ev.act == "prev" then
				runClio({ "prev" }, nil)
			elseif ev.act == "next" then
				runClio({ "next" }, nil)
			elseif ev.act == "stop" then
				runClio({ "stop" }, nil)
			elseif ev.act == "shuffle" then
				runClio({ "queue", "--shuffle" }, nil)
			elseif ev.act == "repeat" then
				local cur = if snapshot then snapshot["repeat"] else "off"
				runClio({ "queue", "--repeat", nextRepeatMode(cur) }, nil)
			elseif ev.act == "vol_down" then
				local cur = if snapshot then snapshot.volume else 1.0
				runClio({ "volume", tostring(math.max(0, math.floor((cur - 0.05) * 100 + 0.5))) }, nil)
			elseif ev.act == "vol_up" then
				local cur = if snapshot then snapshot.volume else 1.0
				runClio({ "volume", tostring(math.min(100, math.floor((cur + 0.05) * 100 + 0.5))) }, nil)
			elseif ev.act == "refresh" then
				refreshQueueSnapshot()
				fetchLibrary(state, cx)
			end
		end
	end,

	save = function(state: PlayerState)
		return {
			tab = state.tab,
			query = state.appliedQuery,
		}
	end,
}

tern.block.define("player", playerBlock)

tern.on("pane_exited", function(ev: PaneExitedEvent, _cx: EffectCx)
	activeBlocks[ev.pane] = nil
end)

tern.on("unload", function(_cx: EffectCx)
	unloading = true
	stopTickTimer()
	if reconnectTimer then
		reconnectTimer:cancel()
		reconnectTimer = nil
	end
	if eventChild then
		eventChild:kill("terminate")
		eventChild = nil
	end
end)

connectEventStream()
