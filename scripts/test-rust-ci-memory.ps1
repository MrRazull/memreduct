#Requires -Version 7.0
# Check both memory contracts independently. Available RAM and the legacy
# decrease in used RAM need not agree when the physical total changes.
[CmdletBinding()]
param([Parameter(Mandatory)]$Report)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
foreach ($key in 'total_before','total_after','available_before','available_after',
    'available_delta','bytes_before','bytes_after','bytes_released') {
    if ($Report.$key -isnot [long]) { throw "Missing or non-integer desktop measurement: $key" }
}
foreach ($side in 'before','after') {
    $total = $Report."total_$side"
    $available = $Report."available_$side"
    if ($total -le 0 -or $available -lt 0 -or $available -gt $total -or
        $Report."bytes_$side" -ne ($total - $available)) {
        throw "Inconsistent desktop memory snapshot: $side"
    }
}
if ($Report.available_delta -ne ($Report.available_after - $Report.available_before) -or
    $Report.bytes_released -ne [Math]::Max([long]0, [long]($Report.bytes_before - $Report.bytes_after))) {
    throw 'Inconsistent desktop memory change'
}
