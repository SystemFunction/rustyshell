$h=@{}; foreach($i in 1..400000){ $h["k$($i % 5000)"] += 1 }; $h.Count; ($h.Values | Measure-Object -Sum).Sum
