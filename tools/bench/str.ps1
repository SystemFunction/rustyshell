$l=[System.Collections.Generic.List[string]]::new(); foreach($i in 1..200000){ $l.Add("item-$i".ToUpper().Replace('ITEM','x')) }; $l.Count; ($l | Sort-Object | Select-Object -First 3) -join ','
