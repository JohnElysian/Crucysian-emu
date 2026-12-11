# The target replaces SettingsInfo.func_code with this zero-argument function.
# The single returned value is already used by the target's own window manager.
def SettingsInfo():
    return {'dockshipsanditems': bool(settings.char.windows.Get('dockshipsanditems', 0))}
