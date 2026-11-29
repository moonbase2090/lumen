local socket = require("socket")
return socket.tcp():connect("127.0.0.1", 80)
