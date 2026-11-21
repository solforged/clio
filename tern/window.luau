--!strict
-- Palette commands for Clio: open the library, and control the player from
-- any pane through `clio ctl`. The player is a daemon that runs while a
-- track is loaded, whether or not a pane shows the library.

local clio = require("./clio")

-- The pane showing the browser in this window: its surface titles it "Clio".
local function browser(cx: WindowCx): number?
	for _, info in cx.session:panes() do
		if info.kind == "terminal" and info.title == "Clio" and info.exited == nil then
			return info.pane
		end
	end
	return nil
end

-- Sends `command` to the player.
local function ctl(command: string)
	tern.process.run(clio.argv({ "ctl", command }), { timeout_ms = 3000 }, function(result: ProcessResult, cx: WindowCx?)
		if result.status ~= 0 and cx then
			cx:toast("error", "Clio is not playing", "Open the library and pick something to play.")
		end
	end)
end

tern.command({
	id = "open",
	title = "Open library",
	icon = "wave",
	run = function(cx: WindowCx)
		local pane = browser(cx)
		if pane then
			cx.layout:focus(pane)
		else
			cx.layout:new_tab({ command = clio.command() })
		end
	end,
})

tern.command({
	id = "toggle",
	title = "Play or pause",
	icon = "play",
	run = function(_cx: WindowCx)
		ctl("toggle")
	end,
})

tern.command({
	id = "next",
	title = "Next track",
	icon = "fast-forward",
	run = function(_cx: WindowCx)
		ctl("next")
	end,
})

tern.command({
	id = "prev",
	title = "Previous track",
	icon = "rewind",
	run = function(_cx: WindowCx)
		ctl("prev")
	end,
})

tern.command({
	id = "stop",
	title = "Stop playback",
	icon = "stop",
	run = function(_cx: WindowCx)
		ctl("stop")
	end,
})
