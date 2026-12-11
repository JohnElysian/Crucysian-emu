// Build-only x86 compiler bridge. Loads the pinned owned target Python DLL;
// no installed interpreter, client process or runtime dependency is required.
using System;
using System.IO;
using System.Runtime.InteropServices;
using System.Security.Cryptography;
using System.Text;

internal static class DevToolsCompiler
{
    const string ExpectedDll = "eaf0139f535c867bb2c7c894ad28af2cc725e550b6f4cac6cf39081ba7c4eb88";
    const string BootstrapHash = "7c2c6ae868f10f7e18fc4f25f0fbcc898a15ffae78aa8b7c5209d228eb16d1ff";
    const string InsiderHash = "647f08ec70c42f846fb748dcd67e63573e3bf2beca1b5e260e0e3c60602b6937";
    const string SettingsHash = "c8eba10ecfc38952daa817b79226f02885f8f15e94c431be3990698f75b769da";
    const string PortraitHash = "cb3b03f31c2ea9f9fa4e2ecf90ee6a771d6cc6eaee13e7e895f14cc43f67be7f";
    [DllImport("kernel32", CharSet=CharSet.Unicode, SetLastError=true)] static extern IntPtr LoadLibrary(string path);
    [DllImport("kernel32", CharSet=CharSet.Ansi, SetLastError=true)] static extern IntPtr GetProcAddress(IntPtr module,string name);
    [DllImport("kernel32", CharSet=CharSet.Unicode, SetLastError=true)] static extern bool SetDllDirectory(string path);
    [UnmanagedFunctionPointer(CallingConvention.Cdecl)] delegate void Init(int signals);
    [UnmanagedFunctionPointer(CallingConvention.Cdecl)] delegate IntPtr Parse(IntPtr source,IntPtr grammar,int start,IntPtr error);
    [UnmanagedFunctionPointer(CallingConvention.Cdecl)] delegate IntPtr Compile(IntPtr node,[MarshalAs(UnmanagedType.LPStr)] string name);
    [UnmanagedFunctionPointer(CallingConvention.Cdecl)] delegate void FreeNode(IntPtr node);
    [UnmanagedFunctionPointer(CallingConvention.Cdecl)] delegate IntPtr NewDict();
    [UnmanagedFunctionPointer(CallingConvention.Cdecl)] delegate IntPtr Eval(IntPtr code,IntPtr globals,IntPtr locals);
    [UnmanagedFunctionPointer(CallingConvention.Cdecl)] delegate IntPtr NamedGet(IntPtr obj,[MarshalAs(UnmanagedType.LPStr)] string key);
    [UnmanagedFunctionPointer(CallingConvention.Cdecl)] delegate int NamedSet(IntPtr obj,[MarshalAs(UnmanagedType.LPStr)] string key,IntPtr value);
    [UnmanagedFunctionPointer(CallingConvention.Cdecl)] delegate IntPtr NewTuple(int count);
    [UnmanagedFunctionPointer(CallingConvention.Cdecl)] delegate int TupleSize(IntPtr tuple);
    [UnmanagedFunctionPointer(CallingConvention.Cdecl)] delegate IntPtr TupleGet(IntPtr tuple,int index);
    [UnmanagedFunctionPointer(CallingConvention.Cdecl)] delegate int TupleSet(IntPtr tuple,int index,IntPtr value);
    [UnmanagedFunctionPointer(CallingConvention.Cdecl)] delegate IntPtr Dump(IntPtr obj,int version);
    [UnmanagedFunctionPointer(CallingConvention.Cdecl)] delegate int StringData(IntPtr obj,out IntPtr data,out int length);
    [UnmanagedFunctionPointer(CallingConvention.Cdecl)] delegate void PrintError();
    [UnmanagedFunctionPointer(CallingConvention.Cdecl)] delegate IntPtr Version();
    static IntPtr module;
    static IntPtr Proc(string name) { IntPtr p=GetProcAddress(module,name); if(p==IntPtr.Zero) throw new Exception("target compiler API absent: "+name); return p; }
    static T Fn<T>(string name) where T:class { return (T)(object)Marshal.GetDelegateForFunctionPointer(Proc(name),typeof(T)); }
    static IntPtr Require(IntPtr p,string operation) { if(p==IntPtr.Zero) { Fn<PrintError>("PyErr_Print")(); throw new Exception("Python compiler failed: "+operation); } return p; }
    static string Hash(string path) { using(var h=SHA256.Create()) using(var f=File.OpenRead(path)) return BitConverter.ToString(h.ComputeHash(f)).Replace("-","").ToLowerInvariant(); }
    static byte[] PythonBytes(IntPtr value) {
        IntPtr data; int size;
        if(Fn<StringData>("PyString_AsStringAndSize")(value,out data,out size)!=0 || size<0 || size>65536) throw new Exception("invalid bounded Python bytes");
        byte[] bytes=new byte[size]; Marshal.Copy(data,bytes,0,size); return bytes;
    }
    static void CheckDefinition(IntPtr code,string name) {
        IntPtr names=Require(Fn<NamedGet>("PyObject_GetAttrString")(code,"co_names"),"module names");
        if(Fn<TupleSize>("PyTuple_Size")(names)!=1 || Encoding.ASCII.GetString(PythonBytes(Fn<TupleGet>("PyTuple_GetItem")(names,0)))!=name) throw new Exception("module must only define "+name);
        byte[] actual=PythonBytes(Require(Fn<NamedGet>("PyObject_GetAttrString")(code,"co_code"),"module code"));
        // CPython 2.7: LOAD_CONST(code), MAKE_FUNCTION(0), STORE_NAME(0),
        // LOAD_CONST(None), RETURN_VALUE. No imports/calls/top-level payload.
        byte[] expected={100,0,0,132,0,0,90,0,0,100,1,0,83};
        if(actual.Length!=expected.Length) throw new Exception("unexpected Bootstrap module instructions");
        for(int i=0;i<expected.Length;i++) if(actual[i]!=expected[i]) throw new Exception("module is not definition-only");
    }
    static IntPtr CompileSource(byte[] source,string virtualName,int start)
    {
        if(source.Length==0 || source.Length>32768 || Array.IndexOf(source,(byte)0)>=0) throw new Exception("source size/encoding bounds");
        IntPtr text=Marshal.AllocHGlobal(source.Length+1),error=Marshal.AllocHGlobal(64);
        try {
            Marshal.Copy(source,0,text,source.Length); Marshal.WriteByte(text,source.Length,0);
            for(int i=0;i<64;i++) Marshal.WriteByte(error,i,0);
            IntPtr tree=Fn<Parse>("PyParser_ParseString")(text,Proc("_PyParser_Grammar"),start,error);
            if(tree==IntPtr.Zero) throw new Exception("Python 2 parse failed for "+virtualName+", error="+Marshal.ReadInt32(error));
            try { return Require(Fn<Compile>("PyNode_Compile")(tree,virtualName),"compile "+virtualName); }
            finally { Fn<FreeNode>("PyNode_Free")(tree); }
        } finally { Marshal.FreeHGlobal(text); Marshal.FreeHGlobal(error); }
    }
    static IntPtr CompileFile(string path,string virtualName) { return CompileSource(File.ReadAllBytes(path),virtualName,257); }
    public static int Main(string[] args)
    {
        try {
            bool settings=args.Length==4 && args[0]=="--settings";
            bool portrait=args.Length==4 && args[0]=="--portrait";
            if(args.Length!=4 || IntPtr.Size!=4) throw new Exception("usage: x86 compiler DLL bootstrap.py insider.py output.marshal OR --settings/--portrait DLL source.py output.marshal");
            string project=Directory.GetParent(AppDomain.CurrentDomain.BaseDirectory.TrimEnd(Path.DirectorySeparatorChar)).Parent.Parent.FullName;
            string sources=Path.Combine(project,"crates","server","dev_tools");
            string dll;
            if(settings || portrait) {
                string dir=Path.Combine(project,"crates","server",settings ? "settings_info" : "portrait_upload");
                string source=settings ? "settings_info.py" : "login_hook.py";
                string payloadName=settings ? "settings_info.marshal" : "login_proof.marshal";
                if(!String.Equals(Path.GetFullPath(args[2]),Path.Combine(dir,source),StringComparison.OrdinalIgnoreCase) || !String.Equals(Path.GetFullPath(args[3]),Path.Combine(dir,payloadName),StringComparison.OrdinalIgnoreCase)) throw new Exception("refusing source/output outside owned payload paths");
                if(Hash(args[2])!=(settings ? SettingsHash : PortraitHash)) throw new Exception("reviewed payload source hash changed");
                dll=Path.GetFullPath(args[1]);
            } else {
                if(!String.Equals(Path.GetFullPath(args[1]),Path.Combine(sources,"bootstrap.py"),StringComparison.OrdinalIgnoreCase) || !String.Equals(Path.GetFullPath(args[2]),Path.Combine(sources,"insider.py"),StringComparison.OrdinalIgnoreCase) || !String.Equals(Path.GetFullPath(args[3]),Path.Combine(sources,"loader.marshal"),StringComparison.OrdinalIgnoreCase)) throw new Exception("refusing source/output outside owned developer-tools paths");
                if(Hash(args[1])!=BootstrapHash || Hash(args[2])!=InsiderHash) throw new Exception("reviewed developer source hash changed");
                dll=Path.GetFullPath(args[0]);
            }
            if(Hash(dll)!=ExpectedDll) throw new Exception("owned target Python DLL hash mismatch");
            if(!SetDllDirectory(Path.GetDirectoryName(dll))) throw new Exception("compiler DLL directory failed");
            module=LoadLibrary(dll);
            if(module==IntPtr.Zero) throw new Exception("target DLL load failed: "+Marshal.GetLastWin32Error());
            Marshal.WriteInt32(Proc("Py_NoSiteFlag"),1);
            Marshal.WriteInt32(Proc("Py_IgnoreEnvironmentFlag"),1);
            Marshal.WriteInt32(Proc("Py_DontWriteBytecodeFlag"),1);
            Fn<Init>("Py_InitializeEx")(0);
            string version=Marshal.PtrToStringAnsi(Fn<Version>("Py_GetVersion")());
            if(!version.StartsWith("2.7.1")) throw new Exception("unexpected target Python compiler version");
            if(portrait) {
                // Compile the reviewed hook for syntax only; never execute it
                // in the build bridge. The signed eval expression executes it
                // in the target GPS globals, then returns the original proof.
                byte[] hook=File.ReadAllBytes(args[2]);
                CompileSource(hook,"<crucysian-portrait-hook>",257);
                var expression=new StringBuilder("(eval(compile('");
                foreach(byte b in hook) expression.Append("\\x").Append(b.ToString("x2"));
                expression.Append("','<crucysian-portrait-hook>','exec'),globals(),globals()),macho.version)[1]\n");
                IntPtr proofCode=CompileSource(Encoding.ASCII.GetBytes(expression.ToString()),"<crucysian-portrait-proof>",258);
                byte[] proof=PythonBytes(Require(Fn<Dump>("PyMarshal_WriteObjectToString")(proofCode,2),"marshal portrait proof"));
                if(proof.Length==0 || proof.Length>8192) throw new Exception("portrait proof exceeds limit");
                File.WriteAllBytes(args[3],proof);
                Console.WriteLine("Python compiler: "+version.Replace("\r"," ").Replace("\n"," "));
                Console.WriteLine("Portrait proof bytes: "+proof.Length);
                return 0;
            }
            if(settings) {
                IntPtr settingsModule=CompileFile(args[2],"<crucysian-settings-info>");
                CheckDefinition(settingsModule,"SettingsInfo");
                IntPtr settingsGlobals=Require(Fn<NewDict>("PyDict_New")(),"settings globals");
                Require(Fn<Eval>("PyEval_EvalCode")(settingsModule,settingsGlobals,settingsGlobals),"define SettingsInfo");
                IntPtr settingsFunction=Require(Fn<NamedGet>("PyDict_GetItemString")(settingsGlobals,"SettingsInfo"),"SettingsInfo function");
                IntPtr settingsCode=Require(Fn<NamedGet>("PyObject_GetAttrString")(settingsFunction,"func_code"),"SettingsInfo code");
                byte[] settingsPayload=PythonBytes(Require(Fn<Dump>("PyMarshal_WriteObjectToString")(settingsCode,2),"marshal SettingsInfo"));
                if(settingsPayload.Length==0 || settingsPayload.Length>4096) throw new Exception("settings payload exceeds limit");
                File.WriteAllBytes(args[3],settingsPayload);
                Console.WriteLine("Python compiler: "+version.Replace("\r"," ").Replace("\n"," "));
                Console.WriteLine("Settings code bytes: "+settingsPayload.Length);
                return 0;
            }
            IntPtr moduleCode=CompileFile(args[1],"<crucysian-bootstrap>");
            CheckDefinition(moduleCode,"Bootstrap");
            IntPtr globals=Require(Fn<NewDict>("PyDict_New")(),"globals");
            // The reviewed bootstrap module only defines Bootstrap; neither
            // Bootstrap nor the panel/service body is executed in this helper.
            Require(Fn<Eval>("PyEval_EvalCode")(moduleCode,globals,globals),"define Bootstrap");
            IntPtr function=Require(Fn<NamedGet>("PyDict_GetItemString")(globals,"Bootstrap"),"Bootstrap function");
            IntPtr code=Require(Fn<NamedGet>("PyObject_GetAttrString")(function,"func_code"),"Bootstrap code");
            IntPtr defaults=Require(Fn<NamedGet>("PyObject_GetAttrString")(function,"func_defaults"),"Bootstrap defaults");
            IntPtr pair=Require(Fn<NewTuple>("PyTuple_New")(2),"Bootstrap tuple");
            if(Fn<TupleSet>("PyTuple_SetItem")(pair,0,code)!=0 || Fn<TupleSet>("PyTuple_SetItem")(pair,1,defaults)!=0) throw new Exception("Bootstrap tuple failed");
            IntPtr payload=Require(Fn<NewDict>("PyDict_New")(),"payload");
            if(Fn<NamedSet>("PyDict_SetItemString")(payload,"Bootstrap",pair)!=0 || Fn<NamedSet>("PyDict_SetItemString")(payload,"Insider",CompileFile(args[2],"<crucysian-insider>"))!=0) throw new Exception("payload assembly failed");
            IntPtr dumped=Require(Fn<Dump>("PyMarshal_WriteObjectToString")(payload,2),"marshal payload");
            IntPtr bytes; int length;
            if(Fn<StringData>("PyString_AsStringAndSize")(dumped,out bytes,out length)!=0 || length<1 || length>65536) throw new Exception("marshal payload exceeds limit");
            byte[] output=new byte[length]; Marshal.Copy(bytes,output,0,length);
            File.WriteAllBytes(args[3],output);
            Console.WriteLine("Python compiler: "+version.Replace("\r"," ").Replace("\n"," "));
            Console.WriteLine("Payload bytes: "+length);
            return 0;
        } catch(Exception e) { Console.Error.WriteLine(e.Message); return 1; }
    }
}
