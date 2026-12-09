create_clock -name clk_src -period 10.0 [get_ports clk_src]
create_clock -name clk_dst -period 13.0 [get_ports clk_dst]
set_clock_groups -asynchronous -group {clk_src} -group {clk_dst}
set_input_delay -clock clk_src 1.0 [get_ports {rst_n send data_in}]
