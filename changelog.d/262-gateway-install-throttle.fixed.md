Gateway reinstall restarts the loaded LaunchAgent with `launchctl kickstart -k` and waits out launchd's roughly 10-second restart throttle before reporting that the installed gateway did not start.
