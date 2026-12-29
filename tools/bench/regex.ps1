$c=0; foreach($i in 1..200000){ if("abc$i-def" -match '(\d+)-(\w+)'){ $c+=$matches[1].Length } }; $c; $t=('a,b;c ' * 50000); ($t -split '[,; ]').Count; ($t -replace '[abc]','x').Length
