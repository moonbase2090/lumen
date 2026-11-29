local co = coroutine.wrap(function() return io.open("lumen-escape-marker", "w") end)
return co()
