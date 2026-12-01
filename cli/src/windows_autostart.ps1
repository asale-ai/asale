$ErrorActionPreference = 'Stop'
try {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    $name = 'AsaleClient-' + $identity.User.Value
    $scheduler = New-Object -ComObject 'Schedule.Service'
    $scheduler.Connect()
    $folder = $scheduler.GetFolder('\')
    $runKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
    $legacy = Get-ItemProperty -LiteralPath $runKey -Name AsaleService -ErrorAction SilentlyContinue

    if ($env:ASALE_BOOT_OPERATION -eq 'enable') {
        $principal = [Security.Principal.WindowsPrincipal]::new($identity)
        if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
            throw 'Open PowerShell as administrator using the Windows account that owns your Asale data.'
        }
        $definition = $scheduler.NewTask(0)
        $definition.RegistrationInfo.Description = 'Start Asale Client in the background when Windows starts.'
        $definition.Principal.UserId = $identity.Name
        $definition.Principal.LogonType = 1 # TASK_LOGON_PASSWORD
        $definition.Principal.RunLevel = 0 # TASK_RUNLEVEL_LUA
        $definition.Settings.ExecutionTimeLimit = 'PT0S'
        $definition.Settings.DisallowStartIfOnBatteries = $false
        $definition.Settings.StopIfGoingOnBatteries = $false
        $trigger = $definition.Triggers.Create(8) # TASK_TRIGGER_BOOT
        $trigger.Delay = 'PT30S'
        $action = $definition.Actions.Create(0) # TASK_ACTION_EXEC
        $action.Path = $env:ASALE_BOOT_EXE
        $action.Arguments = $env:ASALE_BOOT_ARGS
        $action.WorkingDirectory = [IO.Path]::GetDirectoryName($action.Path)

        Write-Host ('Configure unattended start for ' + $identity.Name)
        $secret = Read-Host -Prompt 'Windows account password' -AsSecureString
        if ($secret.Length -eq 0) { throw 'A Windows account password is required.' }
        $buffer = [Runtime.InteropServices.Marshal]::SecureStringToBSTR($secret)
        try {
            # TASK_CREATE_OR_UPDATE = 6. Windows stores the credential.
            $null = $folder.RegisterTaskDefinition($name, $definition, 6, $identity.Name,
                [Runtime.InteropServices.Marshal]::PtrToStringBSTR($buffer), 1, $null)
        } finally {
            [Runtime.InteropServices.Marshal]::ZeroFreeBSTR($buffer)
            $secret.Dispose()
        }
        if ($legacy) { Remove-ItemProperty -LiteralPath $runKey -Name AsaleService }
        return
    }

    try {
        $task = $folder.GetTask($name)
    } catch {
        # HRESULT_FROM_WIN32(ERROR_FILE_NOT_FOUND)
        if ($_.Exception.GetBaseException().HResult -ne -2147024894) { throw }
        $task = $null
    }
    if ($env:ASALE_BOOT_OPERATION -eq 'disable') {
        if ($task) { $folder.DeleteTask($name, 0) }
        if ($legacy) { Remove-ItemProperty -LiteralPath $runKey -Name AsaleService }
    } elseif ($task -and $task.Enabled) {
        Write-Output $task.Path
    } elseif ($legacy) {
        Write-Output 'legacy'
    }
} catch {
    [Console]::Error.WriteLine($_.Exception.Message)
    exit 1
}
