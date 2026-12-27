# Runs a QA flow on a Windows desktop of its own, so its windows never come to the front
# of the screen and nothing typed or clicked there can reach them:
#   powershell -NoProfile -ExecutionPolicy Bypass -File tests\qa\aside.ps1 node tests\qa\guide.mjs --browser ...
# Same output and exit code as the command alone. Nobody can see or close what runs there,
# so everything the command started ends with it, also when this script is stopped.
# Store apps and programs that open a console window of their own still show on the screen;
# the flows start none.
$ErrorActionPreference = 'Stop'
if (-not $args) { throw 'aside.ps1 <program> [arguments]' }
Add-Type -TypeDefinition @'
using System; using System.ComponentModel; using System.Runtime.InteropServices; using System.Text;
public static class Aside {
    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)] struct Startup {
        public int Size; public string Reserved, Desktop, Title; public int X, Y, Width, Height, Columns, Rows, Fill, Flags;
        public short Show, Reserved2Size; public IntPtr Reserved2, Input, Output, Error; }
    [StructLayout(LayoutKind.Sequential)] struct Started { public IntPtr Process, Thread; public int ProcessId, ThreadId; }
    [StructLayout(LayoutKind.Sequential)] struct Limits {
        public long ProcessTime, JobTime; public uint Flags; public UIntPtr MinSet, MaxSet; public uint Processes; public UIntPtr Affinity; public uint Priority, Scheduling;
        public ulong ReadCount, WriteCount, OtherCount, ReadBytes, WriteBytes, OtherBytes; public UIntPtr ProcessMemory, JobMemory, PeakProcess, PeakJob; }
    [DllImport("user32.dll", SetLastError = true, CharSet = CharSet.Unicode)] static extern IntPtr CreateDesktop(string name, IntPtr device, IntPtr mode, int flags, uint access, IntPtr security);
    [DllImport("user32.dll")] static extern bool CloseDesktop(IntPtr desktop);
    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)] static extern bool CreateProcess(string application, StringBuilder command, IntPtr process, IntPtr thread, bool inherit, uint flags, IntPtr environment, string folder, ref Startup startup, out Started started);
    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)] static extern IntPtr CreateJobObject(IntPtr security, string name);
    [DllImport("kernel32.dll", SetLastError = true)] static extern bool SetInformationJobObject(IntPtr job, int kind, ref Limits limits, int size);
    [DllImport("kernel32.dll", SetLastError = true)] static extern bool AssignProcessToJobObject(IntPtr job, IntPtr process);
    [DllImport("kernel32.dll", SetLastError = true)] static extern bool TerminateProcess(IntPtr process, uint code);
    [DllImport("kernel32.dll")] static extern uint ResumeThread(IntPtr thread);
    [DllImport("kernel32.dll")] static extern uint WaitForSingleObject(IntPtr handle, uint milliseconds);
    [DllImport("kernel32.dll")] static extern bool GetExitCodeProcess(IntPtr process, out int code);
    [DllImport("kernel32.dll")] static extern bool CloseHandle(IntPtr handle);
    [DllImport("kernel32.dll")] static extern IntPtr GetStdHandle(int which);
    [DllImport("kernel32.dll")] static extern bool SetHandleInformation(IntPtr handle, uint mask, uint flags);
    static Exception Failed(string what) { return new Win32Exception(Marshal.GetLastWin32Error(), what + ": " + new Win32Exception(Marshal.GetLastWin32Error()).Message); }
    static string Quote(string text) {
        if (text.Length > 0 && text.IndexOfAny(new[] { ' ', '\t', '"' }) < 0) return text;
        var quoted = new StringBuilder("\""); int slashes = 0;
        foreach (char c in text) {
            if (c == '\\') { slashes++; continue; }
            quoted.Append('\\', c == '"' ? slashes * 2 + 1 : slashes).Append(c); slashes = 0;
        }
        return quoted.Append('\\', slashes * 2).Append('"').ToString();
    }
    public static int Run(string[] command, string folder) {
        string name = "manga-lens-qa-" + Guid.NewGuid().ToString("N");
        IntPtr desktop = CreateDesktop(name, IntPtr.Zero, IntPtr.Zero, 0, 0x10000000, IntPtr.Zero);
        if (desktop == IntPtr.Zero) throw Failed("no desktop");
        IntPtr job = CreateJobObject(IntPtr.Zero, null);
        if (job == IntPtr.Zero) throw Failed("no job");
        try {
            var limits = new Limits { Flags = 0x2000 }; // end every process when the job closes
            if (!SetInformationJobObject(job, 9, ref limits, Marshal.SizeOf(limits))) throw Failed("job limits");
            var startup = new Startup { Desktop = "WinSta0\\" + name, Flags = 0x100, Input = GetStdHandle(-10), Output = GetStdHandle(-11), Error = GetStdHandle(-12) };
            startup.Size = Marshal.SizeOf(startup);
            foreach (var handle in new[] { startup.Input, startup.Output, startup.Error }) SetHandleInformation(handle, 1, 1);
            Started started;
            var line = new StringBuilder(String.Join(" ", Array.ConvertAll(command, Quote)));
            // Suspended until it is in the job: nothing it starts can be outside.
            if (!CreateProcess(null, line, IntPtr.Zero, IntPtr.Zero, true, 0x4 | 0x08000000, IntPtr.Zero, folder, ref startup, out started)) throw Failed(command[0]);
            try {
                if (!AssignProcessToJobObject(job, started.Process)) { var error = Failed("job"); TerminateProcess(started.Process, 1); throw error; }
                ResumeThread(started.Thread);
                WaitForSingleObject(started.Process, 0xFFFFFFFF);
                int code; GetExitCodeProcess(started.Process, out code);
                return code;
            } finally { CloseHandle(started.Thread); CloseHandle(started.Process); }
        } finally { CloseHandle(job); CloseDesktop(desktop); }
    }
}
'@
$program = (Get-Command $args[0] -CommandType Application | Select-Object -First 1).Source
exit [Aside]::Run([string[]](@($program) + @($args | Select-Object -Skip 1)), (Get-Location).ProviderPath)
