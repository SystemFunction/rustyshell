class C { [int]$n=0; [void]Inc(){ $this.n++ } [int]Get(){ return $this.n } }; $c=[C]::new(); foreach($i in 1..200000){ $c.Inc() }; $c.Get()
