-- Run by the tests of breadd, its module host and Knead. All must agree.
local failed = {}
local function check(what, ok) if not ok then failed[#failed + 1] = what end end
local function refuses(fn, ...) return not (pcall(fn, ...)) end

-- Values
local v = bread.json.decode('{"a":null,"b":[1,2],"c":{"d":true},"e":1.5}')
check("json", v.a == nil and #v.b == 2 and v.c.d == true and v.e == 1.5)
local bad, why = bread.json.decode("{nope")
check("bad json is nil, and says why", bad == nil and type(why) == "string")
check("good json gives one value", select("#", bread.json.decode("1")) == 1 or select(2, bread.json.decode("1")) == nil)
for _, name in ipairs({ "log", "warn", "error" }) do
    check(name .. " takes anything", pcall(bread[name], { 1 }) and pcall(bread[name], nil) and pcall(bread[name], 3))
end

-- What a host may leave out
if bread.state then
    check("state that is not there is nil", bread.state.get("no.such.thing") == nil)
end
if bread.fs and bread.fs.read then
    check("a file that is not there is nil", bread.fs.read("/no/such/file") == nil)
end
if bread.fs and bread.fs.expand then
    local home = bread.fs.expand("~")
    check("expand", home ~= "~" and bread.fs.expand("~/x") == home .. "/x" and bread.fs.expand("~x") == "~x")
    check("exists", bread.fs.exists("/proc") and not bread.fs.exists("/no/such/file"))
    check("readlink", type(bread.fs.readlink("/proc/self")) == "string" and bread.fs.readlink("/proc") == nil)
end
if bread.machine then
    check("machine", #bread.machine.name() > 0 and type(bread.machine.tags()) == "table" and not bread.machine.has_tag("no such tag"))
end

-- Mistakes
check("wait needs a coroutine", refuses(bread.wait, "x"))
check("wait_any needs a coroutine", refuses(bread.wait_any, { "x" }))
check("wait_all needs a coroutine", refuses(bread.wait_all, { "x" }))
check("spawn tells of errors", refuses(bread.spawn, function() error("no") end))
check("a delay below zero", refuses(bread.after, -1, function() end))
check("a delay of words", refuses(bread.every, "soon", function() end))

-- Events and timers
local quiet, once, removed, cancelled, repeated = 0, 0, 0, 0, 0
bread.once("bread.same.twice", function() once = once + 1 end)
local gone = bread.on("bread.same.twice", function() removed = removed + 1 end)
bread.off(gone)
bread.cancel(bread.after(1, function() cancelled = cancelled + 1 end))
local again
again = bread.every(0, function()
    repeated = repeated + 1
    if repeated == 3 then bread.cancel(again) end
end)
local settle = bread.debounce(30, function(a, b, c)
    quiet = quiet + 1
    check("debounce keeps the last arguments", a == 2 and b == nil and c == 3)
end)
settle(1)
settle(2, nil, 3)

local function pause(ms) bread.wait("bread.same.never", { timeout = ms }) end

bread.spawn(function()
    pause(1)
    bread.after(1, function() bread.emit("bread.same.one") end)
    local event = bread.wait("bread.same.*")
    check("wait gets the event", event and event.event == "bread.same.one")
    check("no data is an empty table", event and type(event.data) == "table" and next(event.data) == nil)
    check("wait can time out", bread.wait("bread.same.never", { timeout = 1 }) == nil)

    bread.after(1, function() bread.emit("bread.same.two", { n = 5 }) end)
    local any, pattern = bread.wait_any({ "bread.same.never", "bread.same.t?o" }, { timeout = 3000 })
    check("wait_any", any and any.data.n == 5 and pattern == "bread.same.t?o")
    check("wait_any can time out", bread.wait_any({ "bread.same.never" }, { timeout = 1 }) == nil)

    bread.after(1, function()
        bread.emit("bread.same.a", {})
        bread.emit("bread.same.deep.b", {})
    end)
    local all = bread.wait_all({ "bread.same.a", "bread.same.**.b", "bread.same.a" }, { timeout = 3000 })
    check("wait_all", all["bread.same.a"] and all["bread.same.**.b"] and not all.timed_out)
    all = bread.wait_all({ "bread.same.never" }, { timeout = 1 })
    check("wait_all can time out", all.timed_out == true and all["bread.same.never"] == nil)

    bread.emit("bread.same.twice", {})
    bread.emit("bread.same.twice", {})
    pause(120)
    check("once is once", once == 1)
    check("off", removed == 0)
    check("cancel", cancelled == 0)
    check("every, until cancelled", repeated == 3)
    check("debounce runs once", quiet == 1)
    bread.emit("bread.same.done", { failed = failed, count = #failed })
end)
