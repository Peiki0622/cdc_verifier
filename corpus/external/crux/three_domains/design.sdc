# Authored by cdc_verifier for the qualification corpus (not part of upstream crux).
create_clock -name sys_clk -period 10.0 [get_ports sys_clk]
create_clock -name io_clk -period 41.67 [get_ports io_clk]
create_clock -name slow_clk -period 1000.0 [get_ports slow_clk]
set_clock_groups -asynchronous -group {sys_clk} -group {io_clk} -group {slow_clk}
set_input_delay -clock sys_clk 1.0 [get_ports data_in]
