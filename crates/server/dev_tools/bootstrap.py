# Server-supplied developer loader for the target's stock devToolsClient.
# Python 2.7; this module is compiled by the server's build tooling, not copied
# into the installed client.
def Bootstrap(self, res):
    import types

    self._crucysian_insider_code = res['Insider']

    def Loader(instance):
        import svc

        # Keep any genuine Insider implementation already provided by a
        # client installation. Otherwise register only our small panel.
        namespace = {'__name__': 'crucysian_insider'}
        exec instance._crucysian_insider_code in namespace
        if not hasattr(svc, 'insider'):
            svc.insider = namespace['Insider']
        # The retail client omits the internal slash service requested by its
        # own GM chat handler. This adapter only forwards to server authority.
        if not hasattr(svc, 'slash'):
            svc.slash = namespace['Slash']
        import sys
        if 'dna' not in sys.modules:
            inspection = types.ModuleType('dna')
            inspection.Ship = namespace['ShipInspection']
            sys.modules['dna'] = inspection
        del instance._crucysian_insider_code
        instance.isBootstrapped = True

    self.Loader = types.MethodType(Loader, self, self.__class__)
