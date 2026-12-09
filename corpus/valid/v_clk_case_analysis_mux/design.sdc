create_clock -name func_clk -period 10.0 [get_ports func_clk]
create_clock -name scan_clk -period 40.0 [get_ports scan_clk]
set_clock_groups -asynchronous -group {func_clk} -group {scan_clk}
set_case_analysis 0 [get_ports test_mode]
set_input_delay -clock func_clk 1.0 [get_ports d_in]
