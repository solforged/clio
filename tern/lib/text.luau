--!strict
-- Text and playback helpers both halves of the Clio plugin share.

export type RepeatMode = "off" | "all" | "one"

local VOLUME_STEP_PCT = 5

local text = {}

-- `m:ss`, or `h:mm:ss` from an hour up.
function text.duration(ms: number): string
	local total = math.floor(math.max(ms, 0) / 1000)
	local hours = math.floor(total / 3600)
	local mins = math.floor((total % 3600) / 60)
	local secs = total % 60
	if hours > 0 then
		return string.format("%d:%02d:%02d", hours, mins, secs)
	end
	return string.format("%d:%02d", mins, secs)
end

function text.plural(count: number, noun: string): string
	return if count == 1 then `{count} {noun}` else `{count} {noun}s`
end

function text.trim(s: string): string
	local trimmed = string.gsub(s, "^%s+", "")
	trimmed = string.gsub(trimmed, "%s+$", "")
	return trimmed
end

-- Cuts to `maxChars` characters, ellipsis included, never inside a UTF-8 sequence.
function text.truncate(s: string, maxChars: number): string
	local count, bad = utf8.len(s)
	if count == nil then
		-- Process output can be anything: keep what decodes.
		s = string.sub(s, 1, (bad :: number) - 1)
		count = utf8.len(s)
	end
	if (count :: number) <= maxChars then
		return s
	end
	local firstCut = utf8.offset(s, maxChars) :: number
	return (string.gsub(string.sub(s, 1, firstCut - 1), "%s+$", "")) .. "…"
end

-- The last line `clio` printed to stderr, without its `clio: ` prefix; "" when none.
function text.lastLine(stderr: string): string
	local last = ""
	for line in string.gmatch(stderr, "[^\r\n]+") do
		last = line
	end
	return text.trim((string.gsub(last, "^clio: ", "")))
end

-- What a failed `clio` run says went wrong.
function text.failure(res: ProcessResult): string
	if res.timed_out then
		return "clio timed out"
	end
	local line = text.lastLine(res.stderr)
	if line == "" then
		return `clio exited with status {res.status}`
	end
	return line
end

-- What a raised error says, without the `runtime error: ` Tern puts in front of it.
function text.errorText(err: any): string
	return (string.gsub(tostring(err), "^runtime error: ", ""))
end

function text.nextRepeat(mode: RepeatMode): RepeatMode
	return if mode == "off" then "all" elseif mode == "all" then "one" else "off"
end

-- The next multiple of the step above or below the volume, so presses land on round numbers.
function text.steppedVolumePct(volume: number, direction: number): number
	local pct = math.floor(volume * 100 + 0.5)
	if direction > 0 then
		return math.min(100, math.floor(pct / VOLUME_STEP_PCT) * VOLUME_STEP_PCT + VOLUME_STEP_PCT)
	end
	return math.max(0, math.ceil(pct / VOLUME_STEP_PCT) * VOLUME_STEP_PCT - VOLUME_STEP_PCT)
end

return text
