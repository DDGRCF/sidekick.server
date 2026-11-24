-- Regenerates vectors.json for the Go tests in internal/sid.
-- Run from the repo root:
--   nvim --headless -u NONE --cmd 'set rtp^=/home/r/Scripts/sidekick.nvim' \
--     -l internal/sid/testdata/gen_vectors.lua
local S = require("sidekick.cli.session")

local tmp = vim.fn.tempname()
vim.fn.mkdir(tmp .. "/dir with spaces", "p")
vim.fn.mkdir(tmp .. "/dïr-ünïcode", "p")
vim.fn.mkdir(tmp .. "/a/b", "p")

local cases = {
  { kind = "cwd", cwd = "/home/r/Scripts/sidekick.nvim" },
  { kind = "cwd", cwd = "/home/r/Scripts/sidekick.nvim/" },
  { kind = "cwd", cwd = "/home/r/Scripts/./sidekick.nvim/../sidekick.nvim" },
  { kind = "cwd", cwd = tmp .. "/dir with spaces" },
  { kind = "cwd", cwd = tmp .. "/dïr-ünïcode" },
  { kind = "cwd", cwd = "~/Scripts/sidekick.nvim" },
  { kind = "cwd", cwd = "/tmp/../tmp/./x" },
  { kind = "cwd", cwd = "app/server" },
  { kind = "sid", tool = "codex", cwd = "/home/r/Scripts/sidekick.nvim" },
  { kind = "sid", tool = "codex", cwd = "/home/r/Scripts/sidekick.nvim", instance_id = "a947bb91" },
  { kind = "sid", tool = "antigravity", cwd = "/home/r/Scripts/sidekick.nvim" },
  { kind = "sid", tool = "abcdefghijklmno", cwd = "/tmp/x" }, -- len 15
  { kind = "sid", tool = "abcdefghijklmnop", cwd = "/tmp/x" }, -- len 16
  { kind = "sid", tool = "abcdefghijklmnopq", cwd = "/tmp/x" }, -- len 17
  { kind = "sid", tool = "abcdefghijklmnopqr", cwd = "/tmp/x" }, -- len 18
  { kind = "sid", tool = "codex", cwd = "/home/r/Scripts/sidekick.nvim/" },
  { kind = "sid", tool = "codex", cwd = tmp .. "/dir with spaces", instance_id = "deadbeef" },
}

local out = { nvim_cwd = vim.fn.getcwd(), cases = {} }
for _, c in ipairs(cases) do
  if c.kind == "cwd" then
    c.out = S.cwd({ cwd = c.cwd })
  else
    c.out = S.sid({ tool = c.tool, cwd = c.cwd, instance_id = c.instance_id })
  end
  table.insert(out.cases, c)
end

local f = assert(io.open("internal/sid/testdata/vectors.json", "w"))
f:write(vim.json.encode(out))
f:close()
vim.print("wrote " .. #out.cases .. " cases")
