$n=300000; $a=New-Object bool[] ($n+1); for($i=2;$i*$i -le $n;$i++){ if(-not $a[$i]){ for($j=$i*$i;$j -le $n;$j+=$i){ $a[$j]=$true } } }; $c=0; for($i=2;$i -le $n;$i++){ if(-not $a[$i]){$c++} }; $c
