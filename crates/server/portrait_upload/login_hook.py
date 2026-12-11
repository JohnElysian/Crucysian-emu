# Server-provided Python 2 login hook; never installed in the client.
# The signing wrapper must evaluate this module and return macho.version.
def install_portrait_upload():
    import blue
    import log
    import svc
    import uthread

    cls = getattr(svc, 'evePhoto', None)
    if cls is None:
        raise RuntimeError('Crucysian portrait upload: evePhoto service is unavailable')
    if getattr(cls, '_crucysian_portrait_upload_installed', False):
        return
    original = cls.AddPortrait

    def pending_for_current_account(self):
        user_id = session.userid
        if user_id is None:
            raise RuntimeError('a logged-in account is required')
        if getattr(self, '_crucysian_portrait_account', None) != user_id:
            self._crucysian_portrait_account = user_id
            self._crucysian_portrait_pending = {}
        return self._crucysian_portrait_pending

    def read_bounded(path):
        with open(path, 'rb') as portrait_file:
            data = portrait_file.read(1048577)
        if not data or len(data) > 1048576:
            raise ValueError('portrait JPEG exceeds upload limit')
        return data

    def upload(self, character_id, data):
        for attempt in xrange(3):
            try:
                if sm.RemoteSvc('photoUploadSvc').Upload(character_id, data):
                    return True
            except Exception:
                log.LogException('Crucysian portrait upload attempt failed')
            if attempt < 2:
                blue.pyos.synchro.SleepWallclock(250 * (attempt + 1))
        return False

    def refresh_uploaded_portrait(self, character_id):
        # A failed pre-upload fetch can remain in the stock photo worker's
        # currentlyFetching map. Prime the actual DPI-scaled cache directly
        # through the existing image cacher before charselect asks for it again.
        try:
            if getattr(uicore.desktop, 'dpiScaling', 1.0) <= 1.0:
                return
            tasks = getattr(self, '_crucysian_portrait_refresh_tasks', None)
            if tasks is None:
                tasks = {}
                self._crucysian_portrait_refresh_tasks = tasks
            for key, task in list(tasks.items()):
                if not task.alive:
                    del tasks[key]
            if character_id in tasks:
                log.LogWarn('Portrait uploaded; image refresh is already running')
                return
            if len(tasks) >= 3:
                log.LogWarn('Portrait uploaded; image refresh capacity reached')
                return
            state = {'done': False, 'ready': False}

            def prime():
                try:
                    self.InitializePortraits()
                    state['ready'] = bool(self.portraits.GetImage(character_id, 1024, forceUpdate=True))
                except Exception:
                    log.LogException('Portrait uploaded; image cache refresh failed')
                finally:
                    state['done'] = True

            tasks[character_id] = uthread.new(prime)
            for attempt in xrange(40):
                if state['done']:
                    break
                blue.pyos.synchro.SleepWallclock(50)
            if not state['done']:
                log.LogWarn('Portrait uploaded; image cache refresh is still running')
            elif not state['ready']:
                log.LogWarn('Portrait uploaded; image cache refresh did not complete')
        except Exception:
            log.LogException('Portrait uploaded; image cache refresh failed')

    def submit(self, character_id, data):
        uthread.Lock(self, 'crucysianPortraitUpload')
        try:
            pending = pending_for_current_account(self)
            if data is None:
                data = pending.get(character_id)
                if data is None:
                    path = blue.paths.ResolvePathForWriting(u'cache:/Pictures/Characters/%s_512.jpg' % character_id)
                    data = read_bounded(path)
            if character_id not in pending and len(pending) >= 3:
                raise ValueError('portrait retry capacity reached')
            pending[character_id] = data
            if upload(self, character_id, data):
                pending.pop(character_id, None)
                refresh_uploaded_portrait(self, character_id)
                return True
            return False
        finally:
            uthread.UnLock(self, 'crucysianPortraitUpload')

    def retry(self, character_id=None):
        try:
            if character_id is None:
                character_id = session.charid
            if character_id is None:
                pending = pending_for_current_account(self)
                if len(pending) == 1:
                    character_id = next(iter(pending))
            if character_id is None or character_id <= 0:
                raise ValueError('select the character whose portrait needs uploading')
            if submit(self, character_id, None):
                return True
        except Exception:
            log.LogException('Crucysian portrait upload failed')
        eve.Message('CustomError', {'error': 'The portrait upload could not be confirmed. Please try again.'})
        return False

    def add_portrait(self, portrait_path, character_id):
        result = original(self, portrait_path, character_id)
        try:
            data = read_bounded(portrait_path)
            if submit(self, character_id, data):
                return result
        except Exception:
            log.LogException('Crucysian portrait upload failed')
        import uiconst
        while eve.Message('CustomQuestion', {'header': 'Portrait upload', 'question': 'The portrait upload could not be confirmed. Try again?'}, uiconst.YESNO) == uiconst.ID_YES:
            try:
                if submit(self, character_id, None):
                    return result
            except Exception:
                log.LogException('Crucysian portrait upload failed')
        return result

    cls.AddPortrait = add_portrait
    cls.RetryCrucysianPortraitUpload = retry
    cls._crucysian_portrait_upload_installed = True


install_portrait_upload()
