--!strict
-- Clio Tern host half (Slice 5 skeleton).
-- Owns the daemon-hosted `clio.player` block and the `clio/now-playing`
-- chrome widget, fed by `clio events --jsonl` once Slice 4 lands.

local ui = tern.ui

type NowPlaying = {
	state: string,
	title: string?,
	artist: string?,
	album: string?,
}

local current: NowPlaying? = nil

tern.chrome.widget("now-playing", {
	name = "Clio Now Playing",
	description = "Current track and playback state from Clio",
	icon = "play",
	styles = { "text" },
	render = function(_pane)
		if current == nil or current.title == nil then
			return nil
		end
		local label = if current.artist and current.artist ~= ""
			then `{current.artist} — {current.title}`
			else current.title
		return {
			text = label,
			command = "plugin.clio.play-pause",
		}
	end,
})

type PlayerState = {
	statusText: string,
}

tern.block.define("player", {
	mode = "screen",
	font = "sans",
	init = function(_cx: BlockCx, _args: { string }, _saved: any): PlayerState
		return {
			statusText = "Clio player block ready — awaiting Slice 4 playback daemon.",
		}
	end,
	view = function(state: PlayerState, _cx: BlockCx)
		return {
			main = ui.col({
				ui.card({ head = "Clio Player" }, {
					ui.text(state.statusText),
				}),
			}),
		}
	end,
	title = function(_state: PlayerState): string
		if current and current.title then
			return `Clio · {current.title}`
		end
		return "Clio Player"
	end,
})
