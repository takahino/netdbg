# 段階 E の出口 (D-113): 補助 (encdelta) を使わず、エンジンが作った差分で Edit and Continue を当てる。環境変数
# NETDBG_ENC_ENGINE でエンジンの道にする。定数の書き換えと、止まっている関数の乗り換え (ローカル変数が保たれる)、同じ
# セッションで 2 回当ててもスロットが保たれること、この道で扱わない書き換え (ラムダ) は理由つきで断り元のままなこと。
function Test-EncRust([string]$ArchName, [string]$Exe) {
    $tfm = switch ($script:flavor.Dir) { 'Console' { 'net10.0' } 'Console48' { 'net48' } default { $null } }
    if (-not $tfm) { return }
    $template = Join-Path $root 'tests\smoke\enc'
    $work = Join-Path ([IO.Path]::GetTempPath()) "netdbg-smoke-encrust-$tfm-$ArchName"
    if (Test-Path $work) { Remove-Item -Recurse -Force $work }
    New-Item -ItemType Directory -Force (Join-Path $work 'src') | Out-Null
    $source = Join-Path $work 'src\Program.cs'
    $v0 = [IO.File]::ReadAllText((Join-Path $template 'Engine.cs.txt'))
    [IO.File]::WriteAllText($source, $v0)
    if ((Build-EncApp (Join-Path $work 'src') (Join-Path $work 'bin') $tfm $ArchName 'sdk') -ne 0) {
        Check $ArchName 'EnC (エンジン): 対象をビルドできる' $false
        return
    }
    $app = Join-Path $work 'bin\SmokeEnc.exe'
    $loop = (Get-MarkerLine $source 'loop')
    $v1 = $v0.Replace('return x + 1; // @compute', 'return x + 2; // @compute').Replace('Console.WriteLine(total);', 'Console.WriteLine(total + 1000);')
    $v2 = $v1.Replace('Console.WriteLine(total + 1000);', 'Console.WriteLine(total + 2000);')
    $v3 = $v2.Replace('return x + 2; // @compute', 'return new Func<int>(() => x)(); // @compute')
    $apply = {
        param([string]$Text)
        [IO.File]::WriteAllText($source, $Text)
        Send-DapRequest $s 'netdbg.applyChanges' @{ files = @($source) } -TimeoutMs 60000
    }
    $top = {
        $stop = Wait-DapEvent $s 'stopped' -TimeoutMs 30000
        $frame = @((Send-DapRequest $s 'stackTrace' @{ threadId = $stop.body.threadId; levels = 1 }).body.stackFrames)[0]
        @{ Stop = $stop; Frame = $frame }
    }
    $value = { param($At, [string]$Expression) (Send-DapRequest $s 'evaluate' @{ expression = $Expression; frameId = $At.Frame.id }).body.result }
    $log = Join-Path ([IO.Path]::GetTempPath()) "netdbg-smoke-encrust-$tfm-$ArchName.log"
    $env:NETDBG_ENC_ENGINE = '1'
    try {
        $s = Start-DapSession -Exe $Exe -Arguments @('--interpreter=vscode', "--log=`"$log`"")
    } finally {
        Remove-Item Env:\NETDBG_ENC_ENGINE
    }
    try {
        [void](Send-DapRequest $s 'initialize' @{ adapterID = 'netdbg' })
        [void](Send-DapRequest $s 'launch' @{ program = $app })
        [void](Send-DapRequest $s 'setBreakpoints' @{ source = @{ path = $source }; breakpoints = @(@{ line = $loop }) })
        [void](Send-DapRequest $s 'configurationDone')
        $at = & $top
        Check $ArchName 'EnC (エンジン): Loop の 1 回目で止まる' ($at.Frame.name -eq 'Program.Loop()' -and (& $value $at 'r') -eq '11') "($($at.Frame.name):$($at.Frame.line))"

        $r = & $apply $v1
        Check $ArchName 'EnC (エンジン): 補助を使わずに、定数と出力の書き換えを当てる' ($r.success -and $r.body.status -eq 'applied') "($($r.body.status) $($r.message) $($r.body.problems | ConvertTo-Json -Compress -Depth 5) $($r.body.details -join ' / '))"
        [void](Send-DapRequest $s 'setBreakpoints' @{ source = @{ path = $source }; breakpoints = @(@{ line = $loop }) })
        [void](Send-DapRequest $s 'continue' @{ threadId = $at.Stop.body.threadId })
        $at = & $top
        Check $ArchName 'EnC (エンジン): 次の呼び出しから新しいコード (Compute が 12 を返す)' ($at.Frame.line -eq $loop -and (& $value $at 'r') -eq '12') "($($at.Frame.name):$($at.Frame.line) r=$(& $value $at 'r'))"
        Check $ArchName 'EnC (エンジン): 止まっていた Loop は乗り換わり、ローカル変数が保たれる' ((& $value $at 'total') -eq '11' -and (& $value $at 'i') -eq '1') "(total=$(& $value $at 'total') i=$(& $value $at 'i'))"

        $r = & $apply $v2
        Check $ArchName 'EnC (エンジン): 同じセッションで 2 回目も当てる' ($r.success -and $r.body.status -eq 'applied') "($($r.body.status) $($r.message) $($r.body.problems | ConvertTo-Json -Compress -Depth 5))"
        [void](Send-DapRequest $s 'continue' @{ threadId = $at.Stop.body.threadId })
        $at = & $top
        Check $ArchName 'EnC (エンジン): 2 回当ててもスロットが保たれる' ((& $value $at 'total') -eq '23' -and (& $value $at 'r') -eq '12' -and (& $value $at 'i') -eq '2') "(total=$(& $value $at 'total') r=$(& $value $at 'r') i=$(& $value $at 'i'))"

        $r = & $apply $v3
        Check $ArchName 'EnC (エンジン): この道で扱わない書き換え (ラムダ) は、理由と場所つきで断る' ($r.success -and $r.body.status -eq 'rude' -and @($r.body.problems | Where-Object { $_.message -match '=>' -and $_.line -eq (Get-MarkerLine $source 'compute') }).Count -eq 1) "($($r.body.status) $($r.body.problems | ConvertTo-Json -Compress -Depth 5))"
        $r = & $apply $v2
        Check $ArchName 'EnC (エンジン): 当てたソースに戻せば、当てるものは無い' ($r.success -and $r.body.status -eq 'noChanges') "($($r.body.status) $($r.message))"
        # for で書き換える (Compute は同じ 12 を返す)。行が増えるので、下のメソッド (止まっている Loop も) は行がずれる。
        $v4 = $v2.Replace('return x + 2; // @compute', "int s = x;`r`n        for (int k = 0; k < 2; k++)`r`n        {`r`n            s = s + 1;`r`n        }`r`n        return s; // @compute")
        if ($v0 -notmatch "`r`n") { $v4 = $v4 -replace "`r`n", "`n" }
        $r = & $apply $v4
        Check $ArchName 'EnC (エンジン): for の書き換えも当てる (下のメソッドは行がずれる)' ($r.success -and $r.body.status -eq 'applied') "($($r.body.status) $($r.message) $($r.body.problems | ConvertTo-Json -Compress -Depth 5))"
        $frame = @((Send-DapRequest $s 'stackTrace' @{ threadId = $at.Stop.body.threadId; levels = 1 }).body.stackFrames)[0]
        Check $ArchName 'EnC (エンジン): 止まっている Loop の行も、ずれた先になる' ($frame.line -eq (Get-MarkerLine $source 'loop')) "($($frame.line) / $(Get-MarkerLine $source 'loop'))"

        [void](Send-DapRequest $s 'setBreakpoints' @{ source = @{ path = $source }; breakpoints = @() })
        [void](Send-DapRequest $s 'continue' @{ threadId = $at.Stop.body.threadId })
        [void](Wait-DapEvent $s 'terminated' -TimeoutMs 30000)
        $output = (@($s.Events | Where-Object { $_.event -eq 'output' -and $_.body.category -eq 'stdout' } | ForEach-Object { $_.body.output }) -join '') -split "`r?`n" | Where-Object { $_ }
        Check $ArchName 'EnC (エンジン): 最後まで新しいコードで走る' (($output -join ',') -eq 'start,1011,2023,2035,35,3') "($($output -join ' | '))"
        [void](Stop-DapSession $s)
    } catch {
        Check $ArchName 'EnC (エンジン): 例外なしで終わる' $false "$($_.Exception.Message) (ログ: $log)"
        if (-not $s.Process.HasExited) { $s.Process.Kill() }
    }
}
