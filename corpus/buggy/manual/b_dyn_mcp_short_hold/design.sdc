create_clock -name clk_a -period 5.0  [get_ports clk_a]
create_clock -name clk_b -period 14.0 [get_ports clk_b]
set_clock_groups -asynchronous -group {clk_a} -group {clk_b}
set_input_delay -clock clk_a 0.5 [get_ports {send_a data_in[*]}]
set_output_delay -clock clk_b 0.5 [get_ports {data_out[*] valid_out}]
