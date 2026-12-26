# Deprecations

Tracks API surface currently in its deprecation window per
[`Documentation.md`'s API Stability & Versioning](Documentation.md#api-stability--versioning)
policy; marked `Deprecated` and still functioning, pending removal in a
future major version.

Nothing is deprecated at the moment.

## Taken back: the plain compositor event names (v1.5 to v1.8)

`bread.workspace.*`, `bread.monitor.*` and `bread.window.*` were deprecated in
favour of `bread.hyprland.*` while Hyprland was the only compositor. bread now
works in Knead too, so the plain names are the ones for both, and they stay. Their
`bread.hyprland.*` forms still fire in both compositors.
