-- What is easier to write in Lua. Everything here uses only the events and
-- timers of whoever runs it.
local bread = ...

local function resume(co, ...)
    local ok, err = coroutine.resume(co, ...)
    if not ok then error(err, 0) end
end

--- The coroutine that is running, or an error if there is none.
local function here(name)
    local co, main = coroutine.running()
    if main then
        error("bread." .. name .. " must be called inside a coroutine, such as in bread.spawn", 3)
    end
    return co
end

function bread.spawn(fn)
    resume(coroutine.create(fn))
end

function bread.wait(pattern, opts)
    if type(pattern) ~= "string" then error("bread.wait requires a pattern string", 2) end
    local co = here("wait")
    local timer
    local waiting = bread.once(pattern, function(event)
        if timer then bread.cancel(timer) end
        resume(co, event)
    end)
    if opts and opts.timeout then
        timer = bread.after(opts.timeout, function()
            bread.off(waiting)
            resume(co, nil)
        end)
    end
    return coroutine.yield()
end

--- Listen to several patterns until `finish` is called.
local function listen(patterns, timeout, co, heard, timed_out)
    local ids, timer, over = {}, nil, false
    local function finish(...)
        if over then return end
        over = true
        for _, id in ipairs(ids) do bread.off(id) end
        if timer then bread.cancel(timer) end
        resume(co, ...)
    end
    for _, pattern in ipairs(patterns) do
        ids[#ids + 1] = bread.once(pattern, function(event)
            if not over then heard(finish, pattern, event) end
        end)
    end
    if timeout then
        timer = bread.after(timeout, function() timed_out(finish) end)
    end
end

function bread.wait_any(patterns, opts)
    if type(patterns) ~= "table" then error("bread.wait_any requires a table of patterns", 2) end
    listen(patterns, opts and opts.timeout, here("wait_any"), function(finish, pattern, event)
        finish(event, pattern)
    end, function(finish) finish(nil, nil) end)
    return coroutine.yield()
end

function bread.wait_all(patterns, opts)
    if type(patterns) ~= "table" then error("bread.wait_all requires a table of patterns", 2) end
    local co = here("wait_all")
    local wanted, seen, left, results = {}, {}, 0, {}
    for _, pattern in ipairs(patterns) do
        if not seen[pattern] then
            seen[pattern] = true
            left = left + 1
            wanted[left] = pattern
        end
    end
    if left == 0 then return results end
    listen(wanted, opts and opts.timeout, co, function(finish, pattern, event)
        results[pattern] = event
        left = left - 1
        if left == 0 then finish(results) end
    end, function(finish)
        results.timed_out = true
        finish(results)
    end)
    return coroutine.yield()
end

function bread.debounce(delay, fn)
    local timer
    return function(...)
        local args = table.pack(...)
        if timer then bread.cancel(timer) end
        timer = bread.after(delay, function()
            timer = nil
            fn(table.unpack(args, 1, args.n))
        end)
    end
end
