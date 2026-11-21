--!strict
-- How both halves run the clio binary.

local M = {}

-- This checkout's release build: the plugin is linked from <repo>/tern.
local BUILT = tern.plugin.dir .. "/../target/release/clio"

-- The binary when its path is known: $CLIO_BIN, else this checkout's build.
local function known(): string?
	local set = tern.getenv("CLIO_BIN")
	if set ~= nil and set ~= "" then
		return set
	end
	return if tern.fs.exists(BUILT) then BUILT else nil
end

-- The argv that runs clio with `args`. Without a known path it goes through
-- the login shell: a GUI process's PATH lacks what the shell's profile adds.
function M.argv(args: { string }): { string }
	local bin = known()
	local argv = if bin then { bin } else { tern.getenv("SHELL") or "/bin/sh", "-lc", 'exec clio "$@"', "clio" }
	for _, arg in args do
		table.insert(argv, arg)
	end
	return argv
end

-- The shell command line that runs the browser in a pane, whose shell has
-- the login PATH.
function M.command(): string
	local quoted = string.gsub(known() or "clio", "'", "'\\''")
	return "exec '" .. quoted .. "'"
end

return M
