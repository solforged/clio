--!strict
-- The now-playing widget. The host half runs beside the player, so every
-- window attached to this host shows what it plays. `clio watch` prints a
-- JSON status line at every playback change, says `stopped` while no player
-- runs, and ends when its stdin closes: a reload of this VM takes it along.

local clio = require("./clio")

type Status = { state: string, title: string?, artist: string?, album: string? }

local ACTIONS = { prev = true, toggle = true, next = true }

local status: Status = { state = "stopped" }
local watch: Child? = nil

-- `value`, or `fallback` when a tag is missing.
local function tag(value: string?, fallback: string): string
	return if value ~= nil and value ~= "" then value else fallback
end

tern.chrome.widget("now-playing", {
	name = "Now playing",
	description = "The track Clio plays, with previous, pause and next on its card.",
	icon = "wave",
	render = function(_pane: StatusPaneInfo?): WidgetView?
		if status.state == "stopped" then
			return nil
		end
		local playing = status.state == "playing"
		local title = tag(status.title, "Untitled")
		local artist = tag(status.artist, "Unknown artist")
		local card: { WidgetCardRow } = {
			{ label = "Title", text = title },
			{ label = "Artist", text = artist },
			{ label = "Album", text = tag(status.album, "Unknown album") },
			{
				id = "transport",
				text = if playing then "Playing" elseif status.state == "loading" then "Loading" else "Paused",
				actions = {
					{ id = "prev", label = "Previous" },
					{ id = "toggle", label = if playing then "Pause" else "Play" },
					{ id = "next", label = "Next" },
				},
			},
		}
		return {
			text = `{title} — {artist}`,
			icon = if playing then "play" else "pause",
			tone = if playing then "accent" else "muted",
			command = "plugin.clio.open",
			card = card,
		}
	end,
})

tern.on("widget_action", function(ev: WidgetActionEvent, _cx: EffectCx)
	if ev.widget == "now-playing" and ACTIONS[ev.act] then
		-- The player's answer comes back through the watch.
		tern.process.run(clio.argv({ "ctl", ev.act }), { timeout_ms = 3000 }, function(_result: ProcessResult) end)
	end
end)

-- A missing binary must not take the palette commands down with it.
local started, err = pcall(function()
	watch = tern.process.spawn(clio.argv({ "watch" }), {
		stdout = function(line: string)
			local ok, decoded = pcall(tern.json.decode, line)
			if ok and type(decoded) == "table" and type(decoded.state) == "string" then
				status = decoded
				tern.chrome.refresh()
			end
		end,
		exit = function(_result: SpawnExit)
			watch = nil
			status = { state = "stopped" }
			tern.chrome.refresh()
		end,
	})
end)
if not started then
	tern.log.warn("clio: cannot watch the player:", err)
end

tern.on("unload", function()
	if watch then
		watch:kill()
	end
end)
