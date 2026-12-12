--!strict
-- Clio Tern window half.
-- Registers command palette entries, bindable playback actions, fuzzy `cx:pick`
-- launchers over the local Clio library, and quick openers for the `clio player`
-- and `clio review` surfaces. The `tern-clio:` link route is how the host's widget
-- card opens them.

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

-- A TSP surface `clio` draws in a pane of its own, and the name its tab carries.
type Surface = { command: string, tabName: string }

local PLAYER: Surface = { command = "clio player", tabName = "Clio player" }
local REVIEW: Surface = { command = "clio review", tabName = "Clio review" }

local function trim(text: string): string
	return (text:gsub("^%s+", ""):gsub("%s+$", ""))
end

local function formatDuration(ms: number): string
	local total = math.floor(math.max(ms, 0) / 1000)
	local mins = math.floor(total / 60)
	local secs = total % 60
	return string.format("%d:%02d", mins, secs)
end

local function runClio(args: { string }, label: string, successToast: boolean?)
	if tern.runtime.os == "ios" then
		return
	end
	local argv = { "clio" }
	for _, arg in args do
		table.insert(argv, arg)
	end
	tern.process.run(argv, { timeout_ms = 8000 }, function(result, cx)
		if not cx then
			return
		end
		if result.status ~= 0 then
			local err = trim(result.stderr)
			cx:toast("error", label, if err ~= "" then err else `clio exited with status {result.status}`)
		elseif successToast then
			local out = trim(result.stdout)
			if out ~= "" then
				cx:toast("info", label, out)
			end
		end
	end)
end

tern.command({
	id = "play-pause",
	title = "Clio: Play / Pause",
	icon = "play",
	run = function()
		runClio({ "pause" }, "Clio: Play / Pause", false)
	end,
})

tern.command({
	id = "next",
	title = "Clio: Next Track",
	icon = "frame-next",
	run = function()
		runClio({ "next" }, "Clio: Next Track", false)
	end,
})

tern.command({
	id = "prev",
	title = "Clio: Previous Track",
	icon = "frame-prev",
	run = function()
		runClio({ "prev" }, "Clio: Previous Track", false)
	end,
})

tern.command({
	id = "stop",
	title = "Clio: Stop",
	icon = "stop",
	run = function()
		runClio({ "stop" }, "Clio: Stop", false)
	end,
})

tern.command({
	id = "shuffle",
	title = "Clio: Shuffle Queue",
	icon = "repeat",
	run = function()
		runClio({ "queue", "--shuffle" }, "Clio: Shuffle Queue", false)
	end,
})

tern.command({
	id = "pick-play",
	title = "Clio: Pick Release & Play…",
	icon = "search",
	run = function(cx: WindowCx)
		if tern.runtime.os == "ios" then
			cx:toast("error", "Clio unavailable", "Local processes are not supported on iOS.")
			return
		end
		tern.process.run({ "clio", "ls", "--albums", "--limit", "500", "--json" }, { timeout_ms = 8000 }, function(res, pickCx)
			if not pickCx then
				return
			end
			if res.status ~= 0 then
				local err = trim(res.stderr)
				pickCx:toast("error", "Clio: Pick Release", if err ~= "" then err else "Could not list releases.")
				return
			end
			local ok, decoded = pcall(tern.json.decode, res.stdout)
			if not ok or type(decoded) ~= "table" then
				pickCx:toast("error", "Clio: Pick Release", "Invalid JSON from `clio ls --albums --json`.")
				return
			end
			local releases = decoded :: { ReleaseRow }
			if #releases == 0 then
				pickCx:toast("info", "Clio library is empty", "Run `clio scan` or `clio import` first.")
				return
			end
			local items: { PickItem } = {}
			for _, rel in releases do
				local year = if rel.year then tostring(rel.year) else "----"
				table.insert(items, {
					label = `{rel.album_artist} — {rel.title}`,
					detail = `{year} · {rel.track_count} tracks · {formatDuration(rel.total_length_ms)}`,
					group = rel.idiom,
					icon = "play",
					release_id = rel.id,
				})
			end
			pickCx:pick({
				items = items,
				placeholder = "Search releases to play…",
				icon = "play",
				action = "Play",
			}):next(function(chosen, err, afterCx)
				if err or not chosen then
					return
				end
				local relId = (chosen :: any).release_id
				if relId then
					runClio({ "play", "--release", tostring(relId) }, "Clio: Playing Release", true)
				elseif afterCx then
					afterCx:toast("error", "Clio: Pick Release", "Missing release ID.")
				end
			end)
		end)
	end,
})

tern.command({
	id = "pick-track",
	title = "Clio: Pick Track & Play…",
	icon = "search",
	run = function(cx: WindowCx)
		if tern.runtime.os == "ios" then
			cx:toast("error", "Clio unavailable", "Local processes are not supported on iOS.")
			return
		end
		tern.process.run({ "clio", "ls", "--limit", "500", "--json" }, { timeout_ms = 8000 }, function(res, pickCx)
			if not pickCx then
				return
			end
			if res.status ~= 0 then
				local err = trim(res.stderr)
				pickCx:toast("error", "Clio: Pick Track", if err ~= "" then err else "Could not list tracks.")
				return
			end
			local ok, decoded = pcall(tern.json.decode, res.stdout)
			if not ok or type(decoded) ~= "table" then
				pickCx:toast("error", "Clio: Pick Track", "Invalid JSON from `clio ls --json`.")
				return
			end
			local tracks = decoded :: { TrackRow }
			if #tracks == 0 then
				pickCx:toast("info", "Clio library is empty", "Run `clio scan` or `clio import` first.")
				return
			end
			local items: { PickItem } = {}
			for _, tr in tracks do
				table.insert(items, {
					label = `{tr.artist} — {tr.title}`,
					detail = `{tr.album} · {formatDuration(tr.length_ms)} · {string.upper(tr.format)}`,
					icon = "play",
					track_id = tr.id,
				})
			end
			pickCx:pick({
				items = items,
				placeholder = "Search tracks to play…",
				icon = "play",
				action = "Play",
			}):next(function(chosen, err, _afterCx)
				if err or not chosen then
					return
				end
				local trackId = (chosen :: any).track_id
				if trackId then
					runClio({ "play", "--track", tostring(trackId) }, "Clio: Playing Track", true)
				end
			end)
		end)
	end,
})

tern.command({
	id = "play-query",
	title = "Clio: Play Query…",
	icon = "play",
	run = function(cx: WindowCx)
		cx:prompt({
			placeholder = "composer:bach year:1990s idiom:score",
			icon = "play",
			action = "Play",
		}):next(function(query, err, _afterCx)
			if err or not query then
				return
			end
			local trimmed = trim(query)
			if trimmed == "" then
				return
			end
			runClio({ "play", trimmed }, "Clio: Play Query", true)
		end)
	end,
})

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
	title = "Clio: Open Player",
	icon = "play",
	run = function(cx: WindowCx)
		openSurface(cx, PLAYER)
	end,
})

tern.command({
	id = "review-inbox",
	title = "Clio: Open Review Queue",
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
