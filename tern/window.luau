--!strict
-- Clio Tern window half (Slice 5 skeleton).
-- Registers global command palette actions and keybindable transport commands
-- backed by the `clio` CLI.

local function runClio(args: { string }, label: string)
	local argv = { "clio" }
	for _, arg in args do
		table.insert(argv, arg)
	end
	tern.process.run(argv, { timeout_ms = 5000 }, function(result, cx)
		if not cx then
			return
		end
		if result.status ~= 0 then
			local err = (result.stderr:gsub("^%s+", ""):gsub("%s+$", ""))
			cx:toast("error", label, if err ~= "" then err else `clio exited with status {result.status}`)
		end
	end)
end

tern.command({
	id = "play-pause",
	title = "Clio: Play / Pause",
	icon = "play",
	run = function()
		runClio({ "pause" }, "Clio: Play / Pause")
	end,
})

tern.command({
	id = "next",
	title = "Clio: Next Track",
	run = function()
		runClio({ "next" }, "Clio: Next Track")
	end,
})

tern.command({
	id = "prev",
	title = "Clio: Previous Track",
	run = function()
		runClio({ "prev" }, "Clio: Previous Track")
	end,
})

tern.command({
	id = "open-player",
	title = "Clio: Open Player Block",
	icon = "play",
	run = function(cx: WindowCx)
		if not cx:new_block("clio.player", {}, "beside") then
			cx:toast("error", "Could not open Clio Player", "The Clio host plugin is not ready.")
		end
	end,
})
