# Exercise the program-file and input-file adapters together.
NR == 1 { print FILENAME, NF, $NF }
END { print (FNR > 0) }
