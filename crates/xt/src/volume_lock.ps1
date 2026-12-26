function Get-VolumeLock {
    # FSCTL_LOCK_VOLUME is atomic and refuses open files. Never force a dismount.
    Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
using Microsoft.Win32.SafeHandles;
public static class AirVolume {
    [DllImport("kernel32.dll", SetLastError=true, CharSet=CharSet.Unicode)]
    static extern SafeFileHandle CreateFile(string name, uint access, uint share, IntPtr flags, uint mode, uint attrs, IntPtr other);
    [DllImport("kernel32.dll", SetLastError=true)]
    static extern bool DeviceIoControl(SafeFileHandle h, uint code, IntPtr i, uint n, IntPtr o, uint m, out uint ret, IntPtr ptr);
    public static SafeFileHandle TryLock() {
        var h = CreateFile(@"\\.\__DRIVE__:", 0xc0000000, 3, IntPtr.Zero, 3, 0, IntPtr.Zero);
        uint result;
        if (!h.IsInvalid && DeviceIoControl(h, 0x90018, IntPtr.Zero, 0, IntPtr.Zero, 0, out result, IntPtr.Zero)) return h;
        int error = Marshal.GetLastWin32Error();
        h.Dispose();
        if (error != 5 && error != 32 && error != 33) throw new System.ComponentModel.Win32Exception(error);
        return null;
    }
}
'@
    return [AirVolume]::TryLock()
}
