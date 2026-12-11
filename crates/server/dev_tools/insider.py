# Small, local developer panel supplied through the stock devTools loader.
# Python 2.7. Gameplay mutations remain authorized by the slash service.
import service
import uicls
import uiconst
import log
import menu
import blue


def queue_slash_feedback(window, command, text):
    # 00451.py's InputKeyUp calls this private method after SlashCmd returns
    # (and also in its exception path). Follow that exact echo, not a timer:
    # logger.AddText between the RPC and echo can itself yield a tasklet.
    import stackless
    if window is None:
        return
    name = '_Channel__LocalEcho'
    state = getattr(window, '_crucysianSlashFeedback', None)
    if state is not None:
        state['prune'](window.destroyed)
        state = getattr(window, '_crucysianSlashFeedback', None)
    if window.destroyed:
        return
    if state is None:
        instance_dict = window.__dict__
        had_override = name in instance_dict
        previous_override = instance_dict.get(name)
        original = getattr(window, name)
        state = {'pending': {}, 'original': original}

        def completed_echo(message):
            tasklet = stackless.getcurrent()
            pending = state['pending'].get(tasklet)
            matched = pending is not None and message in pending[0]
            try:
                result = state['original'](message)
            except:
                if matched:
                    finish(tasklet, False)
                raise
            if matched:
                finish(tasklet, True)
            if state['pending']:
                prune(False)
            return result

        def finish(tasklet, echoed):
            pending = state['pending'].pop(tasklet, None)
            if not state['pending']:
                if getattr(window, name, None) is completed_echo:
                    if had_override:
                        setattr(window, name, previous_override)
                    else:
                        delattr(window, name)
                if getattr(window, '_crucysianSlashFeedback', None) is state:
                    delattr(window, '_crucysianSlashFeedback')
            if echoed and pending is not None and not window.destroyed:
                try:
                    window.Speak(pending[1], const.ownerSystem)
                except Exception:
                    pass

        def prune(clear):
            for tasklet in list(state['pending']):
                if clear or not tasklet.alive:
                    finish(tasklet, False)

        state['prune'] = prune
        setattr(window, name, completed_echo)
        window._crucysianSlashFeedback = state
    tasklet = stackless.getcurrent()
    if tasklet in state['pending'] or len(state['pending']) >= 32:
        log.LogWarn('Slash feedback queue is full or already registered')
        return
    if len(text) > 4096:
        text = text[:4096] + u'...'
    state['pending'][tasklet] = (('/slash: ' + command,
                                  '/slash failed: ' + command), text)


class Slash(service.Service):
    __guid__ = 'svc.slash'
    __dependencies__ = []
    __notifyevents__ = []
    __exportedcalls__ = {'SlashCmd': []}

    def Run(self, memStream=None):
        service.Service.Run(self, memStream)

    def SlashCmd(self, command):
        import sys
        import uiutil
        window = None
        frame = None
        candidate = None
        try:
            # Capture the originating stock channel before the remote call
            # yields. Changing the active tab must not redirect its result.
            for depth in xrange(1, 5):
                try:
                    frame = sys._getframe(depth)
                except ValueError:
                    break
                candidate = frame.f_locals.get('self')
                if frame.f_code.co_name == 'InputKeyUp' and getattr(candidate, '__guid__', None) == 'form.LSCChannel':
                    window = candidate
                    break
        finally:
            frame = None
            candidate = None
        try:
            result = sm.RemoteSvc('slash').SlashCmd(command)
        except Exception as error:
            try:
                details = getattr(error, 'dict', None) or {}
                text = details.get('error') or details.get('info') or unicode(error)
                queue_slash_feedback(window, command, 'Command failed: ' + uiutil.StripTags(unicode(text)))
            except Exception:
                pass
            raise
        if result is not None and window is not None and not window.destroyed:
            try:
                queue_slash_feedback(window, command, uiutil.StripTags(unicode(result)))
            except Exception:
                pass
        return result


def menu_label(text, color):
    return '<color=%s>%s</color>' % (color, text)


class ShipInspection:
    # The stock GM context menu imports the omitted internal dna module only
    # to build this submenu. Provide a real, read-only local inspection tool;
    # fitting and cloning remain separate server features.
    def ImportFromShip(self, shipID, ownerID, deferred=True):
        self.ship_id = shipID
        self.owner_id = ownerID
        return self

    def GetMenuInline(self, spiffy=False, fit=False):
        return [(menu_label('Copy ship manifest', '0xff91c4df'), self.CopyManifest)]

    def CopyManifest(self):
        import blue
        manifest = sm.RemoteSvc('devToolsProvider').GetShipManifest(self.ship_id, self.owner_id)
        blue.pyos.SetClipboardData(manifest)


class AccountRecoveryWindow(uicls.Window):
    __guid__ = 'form.CrucysianAccountRecovery'
    default_windowID = 'crucysianAccountRecovery'
    default_caption = 'Restore account time'
    default_width = 370
    default_height = 210
    default_minSize = (370, 210)

    def ApplyAttributes(self, attributes):
        uicls.Window.ApplyAttributes(self, attributes)
        self.SetTopparentHeight(0)
        box = uicls.Container(parent=self.sr.main, align=uiconst.TOALL, padding=(12, 12, 12, 12))
        uicls.EveLabelMedium(parent=box, align=uiconst.TOTOP, text='Account name', padBottom=4)
        self.account = uicls.SinglelineEdit(parent=box, align=uiconst.TOTOP, maxLength=1024)
        uicls.EveLabelMedium(parent=box, align=uiconst.TOTOP, text='Paid days to set', padTop=6, padBottom=4)
        self.days = uicls.SinglelineEdit(parent=box, align=uiconst.TOTOP, maxLength=5, setvalue='30')
        uicls.Button(parent=box, align=uiconst.TOTOP, label='Restore paid time', func=self.Restore, padTop=8)
        self.status = uicls.EveLabelMedium(parent=box, align=uiconst.TOTOP, text='', padTop=6)

    def Restore(self, *args):
        name = self.account.GetValue().strip()
        days = self.days.GetValue().strip()
        if not name or not days.isdigit() or not 1 <= int(days) <= 36500:
            self.status.text = 'Enter an account name and 1 to 36500 days.'
            return
        operation = 'gm-%s-%s' % (session.userid, blue.os.GetWallclockTime())
        sm.RemoteSvc('devAccount').SetSubscriptionForAccount(name, 'paid', int(days), operation)
        self.status.text = 'Paid time restored. That account can log in again.'


class DeveloperWindow(uicls.Window):
    __guid__ = 'form.CrucysianDeveloperTools'
    default_windowID = 'crucysianDeveloperTools'
    default_caption = 'Crucysian Developer Tools'
    default_width = 440
    default_height = 190
    default_minSize = (360, 170)

    def ApplyAttributes(self, attributes):
        uicls.Window.ApplyAttributes(self, attributes)
        self.SetTopparentHeight(0)
        self.SetCaption('Crucysian Developer Tools')
        self.SetMinSize([360, 170])
        self.SetScope('all')
        container = uicls.Container(parent=self.sr.main, align=uiconst.TOALL,
                                    padding=(12, 12, 12, 12))
        uicls.EveLabelMedium(parent=container, align=uiconst.TOTOP,
                             text='Enter a slash command for the selected character.',
                             padBottom=8)
        self.command = uicls.SinglelineEdit(parent=container, name='command',
                                             align=uiconst.TOTOP, maxLength=1024,
                                             setvalue='/allskills')
        self.command.OnReturn = self.RunCommand
        buttons = uicls.Container(parent=container, align=uiconst.TOTOP,
                                  height=32, padTop=6)
        uicls.Button(parent=buttons, align=uiconst.TOPLEFT, label='Run',
                     func=self.RunCommand, fixedwidth=88)
        self.status = uicls.EveLabelMedium(parent=container, align=uiconst.TOTOP,
                                           text='Ready', padTop=6)

    def RunCommand(self, *args):
        command = self.command.GetValue().strip()
        if not command:
            self.status.text = 'Enter a command.'
            return
        if not command.startswith('/'):
            command = '/' + command
        self.status.text = 'Running...'
        try:
            result = sm.RemoteSvc('slash').SlashCmd(command)
            if not self.destroyed:
                self.status.text = unicode(result) if result is not None else 'Completed.'
        except Exception as error:
            log.LogException()
            if not self.destroyed:
                self.status.text = 'Command failed: %s' % unicode(error)


class DeveloperLauncher(uicls.Window):
    __guid__ = 'form.CrucysianDeveloperLauncher'
    default_windowID = 'crucysianDeveloperLauncher'
    default_caption = 'GM Tools'
    default_width = 260
    default_height = 50
    default_minSize = (260, 50)

    def ApplyAttributes(self, attributes):
        uicls.Window.ApplyAttributes(self, attributes)
        self.SetTopparentHeight(0)
        self.SetCaption('GM Tools')
        self.SetMinSize([260, 50])
        self.width = 260
        self.height = 50
        self.SetScope('all')
        container = uicls.Container(parent=self.sr.main, align=uiconst.TOALL,
                                    padding=(6, 2, 6, 2))
        self.buttons = {}
        left = 0
        for category, width in (('Character', 66), ('Wallet', 54),
                                ('Ships', 50), ('Commands', 72)):
            button = uicls.Button(parent=container, align=uiconst.TOPLEFT,
                                  left=left, top=0,
                                  label=category, fixedwidth=width,
                                  func=self.ShowMenu, args=(category,))
            button.height = 18
            button.GetMenu = lambda category=category: self.GetMenu(category)
            button.GetMenuPosition = self.GetMenuPosition
            self.buttons[category] = button
            left += width

    def GetMenuPosition(self, button):
        return (button.absoluteLeft, button.absoluteBottom + 2)

    def ShowMenu(self, category):
        menu.KillAllMenus()
        menu.ShowMenu(self.buttons[category])

    def GetMenu(self, category):
        if category == 'Character':
            return [
                (menu_label('All skills', '0xff91c4df'), self.RunPreset, ('/allskills',)),
                (menu_label('GM skills', '0xffd3aff2'), self.RunPreset, ('/gmskills',)),
                (menu_label('Retry portrait upload', '0xff91c4df'), self.RetryPortrait),
                None,
                (menu_label('Account time', '0xffe6c58b'), [
                    ('Show account time', self.ShowSubscription),
                    ('Paid - 30 days', self.ChangeSubscription, ('paid', 30)),
                    ('Paid - 10 years', self.ChangeSubscription, ('paid', 3650)),
                    ('Trial - 14 days', self.ChangeSubscription, ('trial', 14)),
                    ('Expire account', self.ChangeSubscription, ('expired', 0)),
                    None,
                    ('Restore another account...', self.RestoreAccount),
                ]),
            ]
        if category == 'Wallet':
            return [
                (menu_label('1 million ISK', '0xffe6c58b'), self.RunPreset, ('/isk 1000000',)),
                (menu_label('100 million ISK', '0xffe6c58b'), self.RunPreset, ('/isk 100000000',)),
                (menu_label('Custom amount...', '0xffe6c58b'), self.OpenISK),
                None,
                (menu_label('1,000 AUR', '0xffd3aff2'), self.RunPreset, ('/aur 1000',)),
                (menu_label('10,000 AUR', '0xffd3aff2'), self.RunPreset, ('/aur 10000',)),
                (menu_label('Custom AUR amount...', '0xffd3aff2'), self.OpenAUR),
            ]
        if category == 'Ships':
            return [
                (menu_label('Enter ship hangar', '0xff91c4df'), self.EnterHangar),
                (menu_label("Enter Captain's Quarters", '0xff91c4df'), self.EnterCQ),
                None,
                (menu_label('Unpublished ships', '0xffd3aff2'), self.RunPreset, ('/gmships',)),
            ]
        return [
            (menu_label('Unpublished equipment and charges', '0xffd3aff2'), self.RunPreset, ('/gmweapons',)),
            (menu_label('Issue another unpublished package', '0xffd3aff2'), self.RunPreset, ('/gmweapons again',)),
            None,
            (menu_label('Equipment stress package', '0xffd3aff2'), self.RunPreset, ('/gmitems',)),
            None,
            (menu_label('Custom command...', '0xff91c4df'), self.OpenCommand),
        ]

    def EnterHangar(self):
        sm.GetService('cmd').CmdEnterHangar()

    def ShowSubscription(self):
        state = sm.RemoteSvc('devAccount').GetSubscription()
        expiry = state['expiresFiletime']
        if expiry is None:
            text = 'This account has no expiry date.'
        else:
            import util
            text = 'Account time ends: %s' % util.FmtDate(expiry, 'll')
        eve.Message('CustomInfo', {'info': text})

    def RetryPortrait(self):
        if sm.GetService('photo').RetryCrucysianPortraitUpload():
            eve.Message('CustomInfo', {'info': 'Your portrait is saved on the server.'})

    def ChangeSubscription(self, state, days):
        operation = 'gm-%s-%s' % (session.userid, blue.os.GetWallclockTime())
        sm.RemoteSvc('devAccount').SetSubscription(state, days, operation)

    def RestoreAccount(self):
        return AccountRecoveryWindow.Open()

    def EnterCQ(self):
        sm.GetService('cmd').CmdEnterCQ()

    def RunPreset(self, command):
        try:
            result = sm.RemoteSvc('slash').SlashCmd(command)
            eve.Message('CustomInfo', {'info': unicode(result) if result is not None else 'Command completed.'})
        except Exception as error:
            log.LogException()
            eve.Message('CustomError', {'error': 'Command failed: %s' % unicode(error)})

    def OpenCommand(self):
        window = DeveloperWindow.Open()
        window.command.SetValue('/')
        return window

    def OpenISK(self):
        window = DeveloperWindow.Open()
        window.command.SetValue('/isk ')
        return window

    def OpenAUR(self):
        window = DeveloperWindow.Open()
        window.command.SetValue('/aur ')
        return window


class Insider(service.Service):
    __guid__ = 'svc.insider'
    __dependencies__ = []
    __notifyevents__ = []
    __exportedcalls__ = {}

    def Run(self, memStream=None):
        service.Service.Run(self, memStream)

    def Show(self, *args, **kwargs):
        return DeveloperLauncher.Open()

    def Toggle(self, *args, **kwargs):
        return DeveloperLauncher.ToggleOpenClose()

    def Reload(self, *args, **kwargs):
        DeveloperLauncher.CloseIfOpen()
        return DeveloperLauncher.Open()
