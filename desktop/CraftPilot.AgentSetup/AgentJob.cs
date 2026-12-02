using System.ComponentModel;
using System.Diagnostics;
using System.Runtime.InteropServices;

using Microsoft.Win32.SafeHandles;

namespace CraftPilot.AgentSetup;

/// <summary>
/// Ett Windows Job Object som tar agenten med sig när panelen försvinner.
///
/// Panelen startar <c>craftpilot-agent.exe</c> som barnprocess, och Windows
/// stänger inga barn när en förälder dör. <c>ApplicationStopping</c> räcker för
/// en vanlig avslutning, men ett hårt dödande — Aktivitetshanteraren, en krasch,
/// en avslutad session — kör inga återkallelser. Med
/// <c>JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE</c> stänger Windows av hela jobbet när
/// panelens handtag stängs, och handtaget stänger Windows även när processen dör
/// utan att städa. Agenten tar i sin tur sina JVM:ar via sitt eget Job Object.
/// </summary>
public sealed class AgentJob : IDisposable
{
    private const uint JobObjectLimitKillOnJobClose = 0x2000;
    private const int JobObjectExtendedLimitInformation = 9;

    private readonly SafeJobHandle? _handle;

    private AgentJob(SafeJobHandle? handle) => _handle = handle;

    /// <summary>Sant när panelen har ett jobb att lägga agenten i.</summary>
    public bool IsActive => _handle is { IsInvalid: false };

    /// <summary>
    /// Skapar jobbet. Panelen är Windows-only, men koden ska inte krascha
    /// någon annanstans: utan Windows blir jobbet inaktivt och
    /// <see cref="Assign"/> svarar false.
    /// </summary>
    public static AgentJob Create()
    {
        if (!OperatingSystem.IsWindows())
        {
            return new AgentJob(null);
        }

        var handle = CreateJobObject(IntPtr.Zero, null);
        if (handle.IsInvalid)
        {
            return new AgentJob(null);
        }

        var limits = new JOBOBJECT_EXTENDED_LIMIT_INFORMATION
        {
            BasicLimitInformation = new JOBOBJECT_BASIC_LIMIT_INFORMATION
            {
                LimitFlags = JobObjectLimitKillOnJobClose,
            },
        };

        var length = Marshal.SizeOf<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>();
        var buffer = Marshal.AllocHGlobal(length);
        try
        {
            Marshal.StructureToPtr(limits, buffer, false);
            if (!SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                buffer,
                (uint)length))
            {
                handle.Dispose();
                return new AgentJob(null);
            }
        }
        finally
        {
            Marshal.FreeHGlobal(buffer);
        }

        return new AgentJob(handle);
    }

    /// <summary>
    /// Lägger processen i jobbet. Måste ske direkt efter start: ett barn som
    /// hinner skapas innan dess hamnar utanför jobbet.
    /// </summary>
    public bool Assign(Process process)
    {
        ArgumentNullException.ThrowIfNull(process);

        if (_handle is null || _handle.IsInvalid)
        {
            return false;
        }

        try
        {
            return AssignProcessToJobObject(_handle, process.Handle);
        }
        catch (Exception error) when (error is InvalidOperationException or Win32Exception)
        {
            // Processen kan redan ha avslutat sig; då finns inget att lägga i jobbet.
            return false;
        }
    }

    /// <summary>
    /// Stänger jobbet, vilket dödar allt som fortfarande ligger i det. Anropas
    /// när agenten stoppats med flit; vid ett hårt panelavslut stänger Windows
    /// handtaget åt oss och gör samma sak.
    /// </summary>
    public void Dispose() => _handle?.Dispose();

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern SafeJobHandle CreateJobObject(IntPtr attributes, string? name);

    [DllImport("kernel32.dll", SetLastError = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool SetInformationJobObject(
        SafeJobHandle job,
        int informationClass,
        IntPtr information,
        uint length);

    [DllImport("kernel32.dll", SetLastError = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool AssignProcessToJobObject(SafeJobHandle job, IntPtr process);

    [StructLayout(LayoutKind.Sequential)]
    private struct JOBOBJECT_BASIC_LIMIT_INFORMATION
    {
        public long PerProcessUserTimeLimit;
        public long PerJobUserTimeLimit;
        public uint LimitFlags;
        public UIntPtr MinimumWorkingSetSize;
        public UIntPtr MaximumWorkingSetSize;
        public uint ActiveProcessLimit;
        public UIntPtr Affinity;
        public uint PriorityClass;
        public uint SchedulingClass;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct IO_COUNTERS
    {
        public ulong ReadOperationCount;
        public ulong WriteOperationCount;
        public ulong OtherOperationCount;
        public ulong ReadTransferCount;
        public ulong WriteTransferCount;
        public ulong OtherTransferCount;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct JOBOBJECT_EXTENDED_LIMIT_INFORMATION
    {
        public JOBOBJECT_BASIC_LIMIT_INFORMATION BasicLimitInformation;
        public IO_COUNTERS IoInfo;
        public UIntPtr ProcessMemoryLimit;
        public UIntPtr JobMemoryLimit;
        public UIntPtr PeakProcessMemoryUsed;
        public UIntPtr PeakJobMemoryUsed;
    }

    private sealed class SafeJobHandle : SafeHandleZeroOrMinusOneIsInvalid
    {
        public SafeJobHandle() : base(ownsHandle: true)
        {
        }

        protected override bool ReleaseHandle() => CloseHandle(handle);

        [DllImport("kernel32.dll", SetLastError = true)]
        [return: MarshalAs(UnmanagedType.Bool)]
        private static extern bool CloseHandle(IntPtr handle);
    }
}
