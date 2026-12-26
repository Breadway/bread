-- dock-workflow: a worked example of bread's workflow engine
-- (bread.workflow + bread.wait), not just a single-event reaction like
-- the other examples in this directory.
--
-- Scenario: when a dock is connected, wait (with a timeout) for the compositor
-- to actually report a new monitor, apply a monitor layout, activate a
-- "docked" profile, wait for the workspace to settle, then notify. Each
-- step is recorded via bread.workflow.step() so `bread workflows` (or the
-- `workflows.list` IPC method) can show exactly where a run is: useful for
-- diagnosing a dock that isn't behaving, since you can see whether it got
-- stuck waiting for the monitor or the workspace change.
--
-- Drop-in: copy into ~/.config/bread/modules/ and adjust the dock device
-- name (see devices.lua) and profile name for your setup.

local M = bread.module({ name = "dock-workflow", version = "1.0.0" })

bread.workflow.define("dock-connected", function()
    bread.workflow.step("waiting for monitor")
    local there = false
    for _, monitor in ipairs(bread.compositor.monitors()) do
        there = there or monitor.name == "HDMI-A-1"
    end
    if not there and not bread.wait("bread.monitor.connected", { timeout = 5000 }) then
        -- The compositor never reported the new monitor within 5s: leave a
        -- breadcrumb rather than silently continuing as if it worked.
        bread.warn("dock-workflow: timed out waiting for monitor to appear")
        error("monitor did not appear in time")
    end

    bread.workflow.step("applying layout")
    bread.compositor.set_monitor({ output = "HDMI-A-1", mode = "preferred", position = "1920x0", scale = 1 })

    bread.workflow.step("activating profile")
    bread.profile.activate("docked")

    bread.workflow.step("waiting for workspace")
    bread.wait("bread.workspace.changed", { timeout = 3000 })

    bread.workflow.step("notifying")
    bread.notify("Dock connected", { title = "bread" })
end)

function M.on_load()
    bread.on("bread.device.dock.connected", function()
        -- deadline covers the whole workflow, independent of each step's
        -- own wait timeout: a safety net in case something hangs
        -- unexpectedly rather than failing cleanly.
        bread.workflow.start("dock-connected", { deadline = 15000 })
    end)
end

return M
