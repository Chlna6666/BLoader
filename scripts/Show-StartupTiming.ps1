param(
    [Parameter(Mandatory)][string]$GameDirectory,
    [ValidateRange(1, 100)][int]$Last = 1,
    [switch]$AsJson
)

$ErrorActionPreference = "Stop"
$root = Get-Item -LiteralPath $GameDirectory
if (!$root.PSIsContainer) { throw "Select the game executable's directory." }
$path = Join-Path $root.FullName "logs\bloader\startup-timing.jsonl"
if (!(Test-Path -LiteralPath $path -PathType Leaf)) {
    throw "No BLoader timing report. Start the host normally with BLOADER_STARTUP_METRICS=1 first."
}
$rows = @(Get-Content -LiteralPath $path -Tail $Last | ForEach-Object {
    try { $_ | ConvertFrom-Json -ErrorAction Stop } catch {}
} | Where-Object schema -eq 1)
if ($rows.Count -eq 0) { throw "No complete startup timing report yet." }
if ($AsJson) {
    $rows | ConvertTo-Json -Depth 6
    return
}
function Show-Ms($value) {
    if ($null -eq $value) { return "not measured" }
    return ("{0:N2} ms" -f $value)
}
function Show-Memory($value) {
    if ($null -eq $value) { return "not measured" }
    return ("{0:N2} MiB private commit, {1:N2} MiB resident, {2:N2} MiB peak resident" -f
        ($value.private_commit_bytes / 1MB), ($value.resident_working_set_bytes / 1MB),
        ($value.peak_resident_working_set_bytes / 1MB))
}
foreach ($row in $rows) {
    [pscustomobject]@{
        Result = $row.outcome
        SpawnRequestToDll = Show-Ms $row.spawn_request_to_dll_ms
        DllToPreloadBegin = Show-Ms $row.dll_to_preload_begin_ms
        Preload = Show-Ms $row.preload_duration_ms
        DllToOriginalEntryRelease = Show-Ms $row.dll_to_original_entry_release_ms
        SpawnRequestToOriginalEntryRelease = Show-Ms $row.spawn_request_to_original_entry_release_ms
        DllToLateAttachComplete = Show-Ms $row.dll_to_late_attach_complete_ms
        FirstPresent = Show-Ms $row.first_present_ms
        ProcessMemoryAtConfig = Show-Memory $row.working_set_and_commit_at_config
        ProcessMemoryAtEnd = Show-Memory $row.working_set_and_commit_at_end
    }
}
