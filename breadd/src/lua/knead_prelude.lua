-- The parts of Hyprland's Lua that Knead has a match for. A dispatcher is a
-- function here, and runs when it is given to hl.dispatch.
local ask = ask
_G.ask = nil

local function refuse(what)
    return function() error("Knead has no " .. what, 0) end
end

local function strict(name, functions)
    return setmetatable(functions, {
        __index = function(_, key) error("Knead has no " .. name .. "." .. tostring(key), 0) end,
    })
end

local function act(action, more)
    local request = more or {}
    request.request, request.action = "do", action
    ask(request)
end

local function state() return ask({ request = "state" }) end

-- "3", "+1" or "e-1", as Knead writes them.
local function workspace(ref)
    local text = tostring(ref)
    local number = tonumber(text:match("^%d+$"))
    if number then return math.tointeger(number) end
    local sign, count = text:match("^[emr]?([+-])(%d+)$")
    if sign then return "e" .. sign .. count end
    error("Knead has no workspace called " .. text, 0)
end

local function each_window(visit)
    local all = state()
    for _, screen in ipairs(all.screens or {}) do
        for _, space in ipairs(screen.workspaces or {}) do
            for _, window in ipairs(space.windows or {}) do
                local found = visit(window, all.windows[tostring(math.tointeger(window.id))], space, screen)
                if found then return found end
            end
        end
    end
end

local function find_window(selector)
    local kind, value = tostring(selector):match("^(%a+):(.*)$")
    local wanted
    if kind == "address" then
        wanted = tonumber((value:gsub("^0x", "")), 16)
    else
        wanted = tonumber(selector)
    end
    return each_window(function(window, about, space, screen)
        local text = kind == "class" and about.app or kind == "title" and about.title
        if window.id == wanted or (text and text == value) then
            return {
                id = math.tointeger(window.id),
                address = string.format("0x%x", math.tointeger(window.id)),
                class = about.app,
                title = about.title,
                pid = about.pid,
                workspace = { id = space.number },
                monitor = { name = screen.name },
            }
        end
    end)
end

local function focused()
    return each_window(function(window, _, _, screen)
        return screen.active and window.focused and math.tointeger(window.id)
    end)
end

local function need_window(selector)
    return find_window(selector) or error("no window matches " .. tostring(selector), 0)
end

local directions = { l = "left", r = "right", u = "up", d = "down" }
local function direction(name)
    return directions[tostring(name):sub(1, 1)] or error("unknown direction " .. tostring(name), 0)
end

-- Something done to a window that is not the one in use: go there and back.
local function on_window(selector, stay, work)
    local before, wanted = focused(), selector and need_window(selector).id
    local space
    for _, one in ipairs(stay and state().workspaces or {}) do
        if one.active then space = math.tointeger(one.number) end
    end
    if wanted then act("show", { window = wanted }) end
    work()
    if not stay then return end
    -- The window itself may have been the one in front.
    if before and wanted and before ~= wanted then
        act("show", { window = before })
    elseif space then
        act("focus", { workspace = space })
    end
end

local function on_focused(action)
    return function(options)
        local selector = type(options) == "table" and options.window or nil
        return function() on_window(selector, selector ~= nil, function() act(action) end) end
    end
end

local dsp = {
    focus = function(options)
        return function()
            if options.workspace then
                act("focus", { workspace = workspace(options.workspace) })
            elseif options.window then
                act("show", { window = need_window(options.window).id })
            elseif options.direction then
                act("focus", { direction = direction(options.direction) })
            else
                error("Knead cannot focus a monitor by name", 0)
            end
        end
    end,
    dpms = function(options)
        local on = (options or {}).action
        return function()
            if on ~= "on" and on ~= "off" then error("Knead needs dpms on or off", 0) end
            ask({ request = "screens", on = on == "on" })
        end
    end,
    exec_cmd = function(command) return function() act("exec", { command = command }) end end,
    exit = function() return function() act("exit") end end,
    window = strict("hl.dsp.window", {
        close = on_focused("close"),
        float = on_focused("float"),
        pseudo = on_focused("pseudo"),
        fullscreen = on_focused("fullscreen"),
        move = function(options)
            return function()
                if options.direction then
                    act("move_dir", { direction = direction(options.direction) })
                    return
                end
                local to = workspace(options.workspace)
                on_window(options.window, options.follow == false, function()
                    act("move", { workspace = to })
                end)
            end
        end,
    }),
    workspace = strict("hl.dsp.workspace", {
        -- Each screen has its own workspaces, so there is nothing to move.
        move = function() return function() end end,
    }),
}

hl = strict("hl", {
    dsp = strict("hl.dsp", dsp),
    dispatch = function(dispatcher)
        dispatcher()
        return { ok = true }
    end,
    monitor = function(options) ask({ request = "use_monitors", monitors = { options } }) end,
    -- Which screen a workspace belongs to is never in doubt here.
    workspace_rule = function() end,
    bind = refuse("keybinds from modules yet"),
    unbind = refuse("keybinds from modules yet"),
    get_window = find_window,
    get_workspace = function(ref)
        local wanted = tonumber(ref)
        for _, screen in ipairs(state().screens or {}) do
            for _, space in ipairs(screen.workspaces or {}) do
                if screen.active and space.number == wanted then
                    local id = math.tointeger(space.number)
                    return { id = id, name = tostring(id), monitor = { name = screen.name } }
                end
            end
        end
    end,
})
