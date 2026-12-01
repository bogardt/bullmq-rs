--[[
  Resolve whether a job should go to the wait or paused list, and whether
  workers should be signaled immediately (false when the queue is paused or
  the global concurrency cap is reached).

  Also returns the queue-level rate limit (meta.max, meta.duration) as raw
  values, or false when unset.
]]
local function getTargetQueueList(queueMetaKey, activeKey, waitKey, pausedKey)
  local queueAttributes = rcall("HMGET", queueMetaKey, "paused", "concurrency", "max", "duration")
  local isPaused = queueAttributes[1]
  local concurrency = tonumber(queueAttributes[2])
  local rateLimitMax = queueAttributes[3]
  local rateLimitDuration = queueAttributes[4]

  if isPaused then
    return pausedKey, true, rateLimitMax, rateLimitDuration
  end

  if concurrency then
    local activeCount = rcall("LLEN", activeKey)
    if activeCount >= concurrency then
      return waitKey, true, rateLimitMax, rateLimitDuration
    end
  end

  return waitKey, false, rateLimitMax, rateLimitDuration
end
