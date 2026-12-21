#!/usr/bin/env lua
--[[
  Shapes: a small module, with a long comment holding `end` and "quotes".
]]
local M = {}
M.__index = M

local DEFAULTS = { color = "red", width = 1 }

--- Creates a shape.
function M.new(kind, size)
  local self = setmetatable({}, M)
  self.kind = kind
  self.size = size or DEFAULTS.width
  return self
end

function M:area()
  if self.kind == "square" then
    return self.size * self.size
  elseif self.kind == "circle" then
    return math.pi * self.size ^ 2
  end
  return 0
end

M.describe = function(self)
  local parts = {}
  for i = 1, 3 do
    parts[#parts + 1] = [[line ]] .. i
  end
  repeat
    local x = table.remove(parts)
  until x == nil
  return string.format("%s(%d)", self.kind, self.size)
end

local function clamp(v, lo, hi)
  local function inner(x)
    return math.max(lo, math.min(hi, x))
  end
  return inner(v)
end

local Palette = {
  name = "base",
  pick = function(i)
    return ({ "red", "green" })[i]
  end,
  nested = {
    mix = function(a, b) return a .. b end,
  },
}

function update(dt)
  while dt > 0 do
    dt = dt // 2
  end
end

return M
