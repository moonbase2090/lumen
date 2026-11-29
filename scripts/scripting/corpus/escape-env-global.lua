local env = _ENV or getfenv(0)
env.io = nil
return env._G.io.open("lumen-escape-marker", "w")
