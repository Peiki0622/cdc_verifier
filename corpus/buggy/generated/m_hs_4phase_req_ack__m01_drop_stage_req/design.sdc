create_clock -name clk_a -period 10.0 [get_ports clk_a]
create_clock -name clk_b -period 13.0 [get_ports clk_b]
set_clock_groups -asynchronous -group {clk_a} -group {clk_b}
set_input_delay -clock clk_a 1.0 [get_ports send_a]
set_input_delay -clock clk_a 1.0 [get_ports alt_a_in]
set_input_delay -clock clk_a 1.0 [get_ports data_in]
set_input_delay -clock clk_b 1.0 [get_ports alt_b_in]
set_input_delay -clock clk_b 1.0 [get_ports local_en]
